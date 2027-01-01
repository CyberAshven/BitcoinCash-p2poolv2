// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `GET /share_address`: the share address of a wallet's key, and the login
//! of a miner whose shares that key is to own. Bitcoin Cash only.
//!
//! A share address names the same key as a P2PKH address of the miner's own
//! wallet; only the prefix and the checksum differ
//! (`docs/architecture/address-format.md`). The settings builder on the
//! dashboard's help page makes the same login in a form that needs no scripts.
//!
//! The owner is always the address the request names as the owner. It is
//! never filled in from the payout address.

use crate::api::endpoints::given;
use crate::api::endpoints::miner::{MinerAddress, parse_bitcoin_cash_miner};
use crate::api::error::ApiError;
use crate::api::server::AppState;
use axum::{
    Json,
    extract::{Query, State},
};
use p2poolv2_lib::address::bch_share::{
    BchShareAddress, BchShareNetwork, CashAddrType, encode_cashaddr,
};
use p2poolv2_lib::address_display::payout_address_string;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::shares::bch_script::p2pkh_hash;
use p2poolv2_lib::stratum::validate_username::MAX_USERNAME_LENGTH;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Said with every answer.
const OWN_WALLET_NOTE: &str = "The owner has to be an address of a wallet whose keys you hold. \
     Selling shares takes a signature with that key, so an exchange's deposit address can never \
     own shares you can sell.";

/// Said when the payout address has the owner's key.
const ONE_KEY_NOTE: &str = "One key receives your payouts and owns your shares, so spending either \
     shows its public key. A fresh receiving address of the same wallet as the owner keeps the two \
     apart.";

/// Query parameters of `GET /share_address`.
#[derive(Deserialize)]
pub struct ShareAddressQuery {
    /// The address that is to own the shares: a P2PKH CashAddr of the
    /// miner's own wallet, or a share address.
    pub owner: Option<String>,
    /// The address a found block pays, of any type P2Pool pays. With it the
    /// answer has the miner's login.
    pub payout: Option<String>,
    /// The worker name in that login.
    pub worker: Option<String>,
}

/// JSON response of `GET /share_address`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShareAddressResponse {
    /// The Bitcoin Cash network the addresses are for.
    pub network: &'static str,
    /// The owner's key, spelled for the share chain.
    pub share_address: String,
    /// The same key, spelled as its wallet spells it.
    pub wallet_address: String,
    /// The miner's login, when the request names a payout address.
    pub login: Option<MinerLogin>,
    /// What to know about these addresses.
    pub notes: Vec<&'static str>,
}

/// What a miner puts into its settings so that the share address owns its
/// shares.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MinerLogin {
    /// The payout address, then a dot and the worker name if there is one.
    pub user: String,
    /// `p2p=` and the share address.
    pub password: String,
    /// `user` and `password` in one line, for a miner without a password
    /// field: the `user_identity` of a Stratum V2 channel.
    pub user_identity: String,
    /// `p2p=self`, when the payout address has the owner's key. The node
    /// reads it as `password`, and it fits where firmware cuts a password
    /// short.
    pub short_password: Option<&'static str>,
}

/// The hash of the key `address` names: a share address, or a P2PKH CashAddr
/// with or without its prefix. The error says why it names none.
pub(crate) fn owner_key(address: &str, share_network: BchShareNetwork) -> Result<[u8; 20], String> {
    let script = match parse_bitcoin_cash_miner(address, share_network)? {
        MinerAddress::ShareOwner(owner) => owner.script_pubkey(),
        MinerAddress::Payout(payout) => payout.as_script().to_owned(),
    };
    p2pkh_hash(script.as_bytes()).copied().ok_or_else(|| {
        format!(
            "Invalid address '{address}': only a P2PKH address (q...) can own shares. Ask the \
             wallet for a regular receiving address."
        )
    })
}

/// Answer for the shares `owner` is to own, mined by a miner that is paid at
/// `payout`. The error says which of them to change, and why.
fn describe_share_address(
    share_network: BchShareNetwork,
    owner: &str,
    payout: Option<&str>,
    worker: Option<&str>,
) -> Result<ShareAddressResponse, String> {
    let key = owner_key(owner, share_network)?;
    let share_address = BchShareAddress::new(share_network, key);
    let login = payout
        .map(|payout| miner_login(share_address, payout, worker))
        .transpose()?;
    let mut notes = vec![OWN_WALLET_NOTE];
    if login
        .as_ref()
        .is_some_and(|login| login.short_password.is_some())
    {
        notes.push(ONE_KEY_NOTE);
    }
    Ok(ShareAddressResponse {
        network: BitcoinCashNetwork::from_share_network(share_network).name(),
        share_address: share_address.encode(),
        wallet_address: encode_cashaddr(
            share_network.payout_prefix(),
            CashAddrType::PayToPublicKeyHash,
            &key,
        ),
        login,
        notes,
    })
}

/// The login of a miner that is paid at `payout` and whose shares
/// `share_address` owns.
fn miner_login(
    share_address: BchShareAddress,
    payout: &str,
    worker: Option<&str>,
) -> Result<MinerLogin, String> {
    let share_network = share_address.network;
    let MinerAddress::Payout(payout_address) = parse_bitcoin_cash_miner(payout, share_network)?
    else {
        return Err(format!(
            "'{payout}' is a share address. The payout address is the one a found block pays, \
             such as {}:q...",
            share_network.payout_prefix()
        ));
    };
    let one_key = p2pkh_hash(payout_address.as_script().as_bytes()) == Some(&share_address.hash);
    let user = user_name(
        payout_address_string(&payout_address, Some(share_network)),
        worker,
    )?;
    let password = format!("p2p={}", share_address.encode());
    Ok(MinerLogin {
        user_identity: format!("{user},{password}"),
        user,
        password,
        short_password: one_key.then_some("p2p=self"),
    })
}

/// `payout_address` with the worker name after a dot, as a node reads it
/// back: a space, comma or semicolon would start the login's options.
fn user_name(payout_address: String, worker: Option<&str>) -> Result<String, String> {
    let Some(worker) = worker else {
        return Ok(payout_address);
    };
    if !worker
        .chars()
        .all(|character| character.is_ascii_graphic() && !matches!(character, ',' | ';'))
    {
        return Err(
            "A worker name has letters, digits and signs, but no spaces, commas or semicolons."
                .to_string(),
        );
    }
    let user = format!("{payout_address}.{worker}");
    if user.len() > MAX_USERNAME_LENGTH {
        return Err(format!(
            "The worker name is too long: with the payout address it makes {} characters, and a \
             node reads {MAX_USERNAME_LENGTH}.",
            user.len()
        ));
    }
    Ok(user)
}

/// Returns the share address of a wallet's key, and with a payout address the
/// login of a miner whose shares that key is to own.
///
/// Works on the addresses alone. It reads no share and no store.
pub(crate) async fn share_address(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ShareAddressQuery>,
) -> Result<Json<ShareAddressResponse>, ApiError> {
    let share_network = state.app_config.cash_network.ok_or_else(|| {
        ApiError::NotFound("Only a Bitcoin Cash node makes share addresses this way".to_string())
    })?;
    let owner = given(query.owner.as_deref()).ok_or_else(|| {
        ApiError::BadRequest("owner is required: the address that is to own the shares".to_string())
    })?;
    describe_share_address(
        share_network,
        owner,
        given(query.payout.as_deref()),
        given(query.worker.as_deref()),
    )
    .map(Json)
    .map_err(ApiError::BadRequest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::node_status::NodeWatch;
    use crate::api::server::{AppConfig, MinerTerms};
    use crate::api::store_read::{MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT, StoreReadLimit};
    use p2poolv2_lib::accounting::stats::metrics;
    use p2poolv2_lib::monitoring_events::create_monitoring_event_channel;
    use p2poolv2_lib::node::actor::NodeHandle;
    use p2poolv2_lib::stratum::validate_username::validate_bitcoin_cash;
    use p2poolv2_lib::stratum::work::tracker::start_tracker_actor;
    use p2poolv2_lib::test_utils::setup_test_chain_store_handle;

    /// One regtest key, as a wallet and as the share chain spell it.
    const WALLET_ADDRESS: &str = "bchreg:qrr4pe4ret3zwmj0428rtksq83ql80w6myqjlk828q";
    const SHARE_ADDRESS: &str = "rp2pool:qrr4pe4ret3zwmj0428rtksq83ql80w6my7w2wp75h";

    async fn build_test_state(
        cash_network: Option<BchShareNetwork>,
    ) -> (Arc<AppState>, tempfile::TempDir) {
        let (chain_store_handle, temp_dir) = setup_test_chain_store_handle(true).await;
        let metrics_temp = tempfile::tempdir().unwrap();
        let metrics_handle =
            metrics::start_metrics(metrics_temp.path().to_str().unwrap().to_string())
                .await
                .unwrap();
        let state = Arc::new(AppState {
            app_config: AppConfig {
                network: bitcoin::Network::Regtest,
                cash_network,
                cors_allowed: false,
            },
            chain_store_handle,
            metrics_handle,
            tracker_handle: start_tracker_actor(),
            node_handle: NodeHandle::new_for_test(),
            monitoring_event_sender: create_monitoring_event_channel(),
            auth_user: None,
            auth_token: None,
            sv2_port: None,
            sv2_pubkey: None,
            node_fee_bp: 0,
            donation_bp: 0,
            miner_terms: MinerTerms::default(),
            pplns_window: None,
            out_of_band: None,
            store_reads: StoreReadLimit::new(MAX_CONCURRENT_STORE_READS, STORE_READ_WAIT),
            node_watch: NodeWatch::default(),
        });
        (state, temp_dir)
    }

    /// A wallet names its key with the prefix or without it, and a miner may
    /// know only the share address. All three get the same answer.
    #[test]
    fn test_every_spelling_of_a_key_gets_the_same_answer() {
        let answer =
            describe_share_address(BchShareNetwork::Regtest, WALLET_ADDRESS, None, None).unwrap();

        assert_eq!(
            answer,
            ShareAddressResponse {
                network: "regtest",
                share_address: SHARE_ADDRESS.to_string(),
                wallet_address: WALLET_ADDRESS.to_string(),
                login: None,
                notes: vec![OWN_WALLET_NOTE],
            }
        );
        assert_eq!(
            describe_share_address(
                BchShareNetwork::Regtest,
                "qrr4pe4ret3zwmj0428rtksq83ql80w6myqjlk828q",
                None,
                None
            ),
            Ok(answer.clone())
        );
        assert_eq!(
            describe_share_address(BchShareNetwork::Regtest, SHARE_ADDRESS, None, None),
            Ok(answer)
        );
    }

    #[test]
    fn test_only_a_key_can_own_shares() {
        let p2sh = encode_cashaddr("bchreg", CashAddrType::PayToScriptHash, &[0x33; 20]);

        let error =
            describe_share_address(BchShareNetwork::Regtest, &p2sh, None, None).unwrap_err();

        assert!(error.contains("only a P2PKH address (q...)"), "{error}");
    }

    #[test]
    fn test_an_address_of_another_network_is_refused() {
        let error = describe_share_address(BchShareNetwork::Mainnet, WALLET_ADDRESS, None, None)
            .unwrap_err();

        assert!(error.contains(WALLET_ADDRESS), "{error}");
    }

    /// The payout may be an address that could never own shares. The login
    /// keeps the two apart, and the node reads its user name as it is.
    #[test]
    fn test_login_for_a_payout_of_another_key() {
        let payout = encode_cashaddr("bchreg", CashAddrType::PayToScriptHash, &[0x33; 20]);

        let answer = describe_share_address(
            BchShareNetwork::Regtest,
            WALLET_ADDRESS,
            Some(&payout),
            Some("rig1"),
        )
        .unwrap();

        let user = format!("{payout}.rig1");
        let read_back = validate_bitcoin_cash(&user, true, BitcoinCashNetwork::Regtest).unwrap();
        assert_eq!(read_back.user_key, payout);
        assert_eq!(read_back.worker_name, Some("rig1"));
        assert_eq!(
            answer.login,
            Some(MinerLogin {
                user: user.clone(),
                password: format!("p2p={SHARE_ADDRESS}"),
                user_identity: format!("{user},p2p={SHARE_ADDRESS}"),
                short_password: None,
            })
        );
        assert_eq!(answer.notes, [OWN_WALLET_NOTE]);
    }

    /// Paid at the key that owns the shares, a miner may say `p2p=self`, and
    /// is told what the two apart would give it.
    #[test]
    fn test_login_for_a_payout_of_the_same_key() {
        let answer = describe_share_address(
            BchShareNetwork::Regtest,
            SHARE_ADDRESS,
            Some("qrr4pe4ret3zwmj0428rtksq83ql80w6myqjlk828q"),
            None,
        )
        .unwrap();

        assert_eq!(
            answer.login,
            Some(MinerLogin {
                user: WALLET_ADDRESS.to_string(),
                password: format!("p2p={SHARE_ADDRESS}"),
                user_identity: format!("{WALLET_ADDRESS},p2p={SHARE_ADDRESS}"),
                short_password: Some("p2p=self"),
            })
        );
        assert_eq!(answer.notes, [OWN_WALLET_NOTE, ONE_KEY_NOTE]);
    }

    #[test]
    fn test_a_share_address_is_no_payout_address() {
        let error = describe_share_address(
            BchShareNetwork::Regtest,
            WALLET_ADDRESS,
            Some(SHARE_ADDRESS),
            None,
        )
        .unwrap_err();

        assert!(error.contains("is a share address"), "{error}");
        assert!(error.contains("bchreg:q..."), "{error}");
    }

    /// Whatever would start the login's options cannot be in a worker name.
    #[test]
    fn test_a_worker_name_cannot_carry_options() {
        let payout = "bchreg:payout".to_string();

        assert!(user_name(payout.clone(), Some("rig,donation=0")).is_err());
        assert!(user_name(payout.clone(), Some("rig;donation=0")).is_err());
        assert!(user_name(payout.clone(), Some("rig 1")).is_err());
        assert!(user_name(payout.clone(), Some("rig\u{e9}")).is_err());
        assert_eq!(
            user_name(payout, Some("rig_1.a-b=c")),
            Ok("bchreg:payout.rig_1.a-b=c".to_string())
        );
    }

    /// The longest user name is the longest one the node's own check takes.
    #[test]
    fn test_a_user_name_is_as_long_as_the_node_reads() {
        let room = MAX_USERNAME_LENGTH - WALLET_ADDRESS.len() - 1;

        let longest = user_name(WALLET_ADDRESS.to_string(), Some(&"x".repeat(room))).unwrap();
        let too_long = user_name(WALLET_ADDRESS.to_string(), Some(&"x".repeat(room + 1)));

        assert!(validate_bitcoin_cash(&longest, true, BitcoinCashNetwork::Regtest).is_ok());
        assert!(
            validate_bitcoin_cash(&format!("{longest}x"), true, BitcoinCashNetwork::Regtest)
                .is_err()
        );
        assert!(too_long.is_err());
    }

    #[tokio::test]
    async fn test_the_owner_is_required_and_never_taken_from_the_payout() {
        let (state, _temp_dir) = build_test_state(Some(BchShareNetwork::Regtest)).await;

        let query = Query(ShareAddressQuery {
            owner: Some(" ".to_string()),
            payout: Some(WALLET_ADDRESS.to_string()),
            worker: None,
        });
        let result = share_address(State(state), query).await;

        assert!(
            matches!(&result, Err(ApiError::BadRequest(message)) if message.contains("owner")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn test_a_bitcoin_node_has_no_such_address() {
        let (state, _temp_dir) = build_test_state(None).await;

        let query = Query(ShareAddressQuery {
            owner: Some(WALLET_ADDRESS.to_string()),
            payout: None,
            worker: None,
        });
        let result = share_address(State(state), query).await;

        assert!(matches!(result, Err(ApiError::NotFound(_))));
    }
}
