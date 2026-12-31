// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The addresses for a miner's login, read from a connected wallet.
//!
//! The help page's form makes a login from two addresses: one that owns the
//! shares and one that is paid. Its buttons connect a wallet as a ticket does
//! ([`wizard`], [`walletconnect`]), ask it for its addresses and nothing else,
//! and end the connection. Two of the addresses then go into the form as if
//! they had been typed.

use super::connector::{Connector, JobStatus};
use super::wizard::Pool;
use super::{PAGE, refuse_other_site, walletconnect, wizard};
use crate::api::dashboard::{DashboardState, connector_redirect, error_page};
use crate::api::error::ApiError;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::post;
use p2poolv2_lib::address::bch_share::{CashAddrType, encode_cashaddr};
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::note::KeyHash;
use std::sync::Arc;
use tower_http::csrf::CsrfLayer;

/// The page with the form.
pub(crate) const HELP: &str = "/dashboard/help";

/// Where the form's buttons go, for the side of the API that a public node
/// opens to anyone.
pub(crate) fn connect_route() -> Router<Arc<DashboardState>> {
    Router::new()
        .route("/dashboard/help/connect/{connector}", post(connect))
        .layer(CsrfLayer::new().with_rejection_response(refuse_other_site))
}

/// Start to connect a wallet, and open the page that says how far it is.
async fn connect(
    State(dashboard): State<Arc<DashboardState>>,
    Path(connector): Path<Connector>,
) -> Response {
    let state = &dashboard.app;
    let network = state
        .app_config
        .cash_network
        .map(BitcoinCashNetwork::from_share_network);
    let Some((out_of_band, network)) = state.out_of_band.as_ref().zip(network) else {
        let reason = "This node connects no wallets: its out-of-band service is off.";
        return error_page(state, ApiError::BadRequest(reason.to_string()));
    };
    let started = match connector {
        Connector::Wizard => wizard::start_login(out_of_band, network).await,
        Connector::WalletConnect => walletconnect::start_login(out_of_band, network).await,
        Connector::CashConnect => {
            Err("This form connects WizardConnect and WalletConnect wallets.".to_string())
        }
    };
    match started {
        Ok(token) => connector_redirect(&format!("{PAGE}/{}/{token}", connector.path())),
        Err(reason) => error_page(state, ApiError::BadRequest(reason)),
    }
}

/// The addresses for the login of a miner whose wallet has these `keys`, of
/// which the `receiving` ones are for payments from others.
pub(super) async fn from_wallet<P: Pool>(
    keys: &[KeyHash],
    receiving: &[KeyHash],
    network: BitcoinCashNetwork,
    pool: &P,
) -> Result<JobStatus, String> {
    let with_shares = pool.most_worth(keys).await?.map(|place| keys[place]);
    let (owner, payout) = owner_and_payout(receiving, with_shares)
        .ok_or_else(|| "The wallet shares no address for payments.".to_string())?;
    let address = |key: KeyHash| {
        let prefix = network.share_network().payout_prefix();
        encode_cashaddr(prefix, CashAddrType::PayToPublicKeyHash, &key)
    };
    Ok(JobStatus::Login {
        owner: address(owner),
        payout: address(payout),
    })
}

/// The key that is to own a miner's shares, and the one to pay. The key that
/// has shares already keeps them. The two differ if the wallet has two, since
/// spending with one key for both shows its public key.
fn owner_and_payout(
    receiving: &[KeyHash],
    with_shares: Option<KeyHash>,
) -> Option<(KeyHash, KeyHash)> {
    let other_than = |taken: Option<KeyHash>| {
        let mut keys = receiving.iter().copied();
        keys.find(|key| Some(*key) != taken)
    };
    let payout = other_than(with_shares).or(with_shares)?;
    let owner = with_shares
        .or_else(|| other_than(Some(payout)))
        .unwrap_or(payout);
    Some((owner, payout))
}

/// See that `status` has the chipnet addresses of these two keys.
#[cfg(test)]
pub(super) fn assert_login(status: &JobStatus, owner: KeyHash, payout: KeyHash) {
    let JobStatus::Login {
        owner: owner_address,
        payout: payout_address,
    } = status
    else {
        panic!("no login: {status:?}");
    };
    let address = |key| encode_cashaddr("bchtest", CashAddrType::PayToPublicKeyHash, &key);
    assert_eq!(owner_address, &address(owner));
    assert_eq!(payout_address, &address(payout));
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: KeyHash = [1; 20];
    const SECOND: KeyHash = [2; 20];
    const THIRD: KeyHash = [3; 20];

    #[test]
    fn a_new_miner_is_paid_at_the_first_key_and_owns_shares_with_the_next() {
        assert_eq!(
            owner_and_payout(&[FIRST, SECOND, THIRD], None),
            Some((SECOND, FIRST))
        );
    }

    #[test]
    fn the_key_with_shares_keeps_them_and_is_not_paid() {
        let receiving = [FIRST, SECOND];
        assert_eq!(
            owner_and_payout(&receiving, Some(FIRST)),
            Some((FIRST, SECOND))
        );
        assert_eq!(
            owner_and_payout(&receiving, Some(SECOND)),
            Some((SECOND, FIRST))
        );
        assert_eq!(
            owner_and_payout(&receiving, Some(THIRD)),
            Some((THIRD, FIRST)),
            "shares on an address for change"
        );
    }

    #[test]
    fn a_wallet_with_one_key_uses_it_for_both() {
        assert_eq!(owner_and_payout(&[FIRST], None), Some((FIRST, FIRST)));
        assert_eq!(
            owner_and_payout(&[FIRST], Some(FIRST)),
            Some((FIRST, FIRST))
        );
        assert_eq!(owner_and_payout(&[], Some(FIRST)), Some((FIRST, FIRST)));
    }

    #[test]
    fn a_wallet_without_a_key_makes_no_login() {
        assert_eq!(owner_and_payout(&[], None), None);
    }
}
