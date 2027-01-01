// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `POST /out_of_band`: hand this node a transaction, or a package of them,
//! that consensus allows but default relay refuses. The node's out-of-band
//! service checks it, prices it and mines it in this node's templates for
//! its own fee (`p2poolv2_lib::out_of_band`, `docs/out-of-band/`). `GET
//! /out_of_band` reports what the service holds, what it trades with the pool
//! and what the pool earned with these transactions; `GET /out_of_band/mined`
//! reports only the last, to whoever may read the share chain. The
//! dashboard's page for people is `crate::api::dashboard::out_of_band`.
//!
//! All but the last are the operator's alone. Sending from a node signs the
//! ticket in the miner's wallet, as on the dashboard: the node holds no miner
//! key. A public node without a login cannot tell who its operator is, and
//! answers them with a 403.
//!
//! The answer to a submission is the service's: taken, with the fee, the
//! bar it cleared and where it went (`placed`: `held`, or `waiting` for
//! room), or refused with the reason. No verdict yet (no template, the node
//! did not answer) is a 503: the service keeps the transaction and checks it
//! again with the next template, unless the reason says to send it again.
//!
//! A transaction stays on this node unless the request says how the pool
//! hears of it, in one of these ways:
//!
//! - `"announce": "fast"`, with `"signature"` (base64, from the miner's
//!   wallet) and `"expiry"` (the last height on the signed line): this node
//!   announces it at once with that wallet-signed ticket. It needs no key on
//!   the node.
//! - `"announce": "private"`, with the same `"signature"` and `"expiry"`
//!   signed for the request line: another miner's node announces it with that
//!   miner's key. This node does not hold it (`placed`: `with_relayer`); the
//!   status says how far it has come, under `notes.sent_through_relayers`.
//! - `"announce": "paid"`: the same for a transaction that pays another
//!   miner's price (`notes.relayers`) in one of its outputs. It needs no
//!   signature.
//! - `"note"`: a note, or a request for another miner, signed elsewhere, in
//!   hex, as `p2poolv2_cli out-of-band sign-note` prints it.
//! - `"envelope": true`: a commit in the newest block must name it and claim
//!   its size, and it is priced at the envelope's bar. Its bytes are late
//!   once the next block is found.
//!
//! What was taken but could not be announced is held on this node all the
//! same, and `not_announced` says why.
//!
//! `POST /out_of_band/quote` checks the same `transactions` and holds
//! nothing: it answers what they pay and what each way in asks of them, or
//! why no miner can take them.

use crate::api::error::ApiError;
use crate::api::server::AppState;
use axum::extract::{DefaultBodyLimit, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::OutOfBandHandles;
use p2poolv2_lib::out_of_band::bar::Route;
use p2poolv2_lib::out_of_band::held::DEFAULT_MAX_HELD_BYTES;
use p2poolv2_lib::out_of_band::note::{Claim, Purpose, SignedClaim};
use p2poolv2_lib::out_of_band::notes::{Announce, NotesHandle, NotesStatus, Submitted};
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::service::{OutOfBandHandle, OutOfBandStatus, Quote, Refused};
use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::mined_payload::PoolIncome;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;
use tokio::time::Instant;

/// Largest request body the route reads: the held store's default size in
/// hex, and room for the JSON around it.
pub(crate) const MAX_OUT_OF_BAND_REQUEST_BYTES: usize = 2 * DEFAULT_MAX_HELD_BYTES as usize + 4096;

/// How this node announces a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AnnounceAs {
    /// With a note the miner's wallet signed for it.
    Fast,
    /// With the note of another miner, who is asked with a request the
    /// miner's wallet signed.
    Private,
    /// With the note of another miner, whom the transactions pay.
    Paid,
}

/// How the request says the pool should hear of the transactions.
#[derive(Debug, PartialEq)]
enum How {
    /// Not at all: they stay on this node.
    Stay,
    /// With this announcement.
    Announce(Announce),
    /// With a wallet-signed ticket for `purpose`, good until `expiry`.
    Wallet {
        purpose: Purpose,
        signature: String,
        expiry: u32,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutOfBandRequest {
    /// The signed transactions, consensus serialized, in hex, parent first.
    transactions: Vec<String>,
    /// Announce them with a note of this node, or of another miner.
    #[serde(default)]
    announce: Option<AnnounceAs>,
    /// The signed note that announces them, or the signed request that has
    /// another miner do it, in hex.
    #[serde(default)]
    note: Option<String>,
    /// Whether they came in an envelope.
    #[serde(default)]
    envelope: bool,
    /// The miner's wallet signature of the ticket line for `fast` or
    /// `private`, in base64.
    #[serde(default)]
    signature: Option<String>,
    /// The last height on that signed line.
    #[serde(default)]
    expiry: Option<u32>,
}

/// What `POST /out_of_band/quote` takes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QuoteRequest {
    /// The signed transactions, as in [`OutOfBandRequest`].
    transactions: Vec<String>,
}

/// The bytes of `transactions`.
fn raw(transactions: &[String]) -> Result<Vec<Vec<u8>>, ApiError> {
    transactions
        .iter()
        .enumerate()
        .map(|(index, hex)| {
            hex::decode(hex.trim()).map_err(|error| {
                ApiError::BadRequest(format!("Transaction {index} is not hex: {error}"))
            })
        })
        .collect()
}

/// The answer to a payload the service did not take: a 503 while there is
/// no verdict on it.
fn not_taken(refused: Refused) -> ApiError {
    match refused {
        Refused::NoVerdict { .. } => ApiError::ServiceUnavailable(refused.to_string()),
        _ => ApiError::BadRequest(refused.to_string()),
    }
}

impl OutOfBandRequest {
    /// How the pool hears of the transactions.
    fn how(&self) -> Result<How, ApiError> {
        let signed = self.signature.is_some() || self.expiry.is_some();
        match (self.announce, self.note.as_deref(), self.envelope) {
            (None, None, false) if !signed => Ok(How::Stay),
            (Some(AnnounceAs::Fast), None, false)
            | (Some(AnnounceAs::Private), None, false) => {
                let purpose = if self.announce == Some(AnnounceAs::Fast) {
                    Purpose::Note
                } else {
                    Purpose::Swap
                };
                let signature = self.signature.clone().ok_or_else(|| {
                    ApiError::BadRequest(
                        "fast and private need \"signature\", the wallet signature of the ticket line, and \"expiry\""
                            .to_string(),
                    )
                })?;
                let expiry = self.expiry.ok_or_else(|| {
                    ApiError::BadRequest(
                        "fast and private need \"signature\" and \"expiry\", the last height on the signed line"
                            .to_string(),
                    )
                })?;
                Ok(How::Wallet {
                    purpose,
                    signature,
                    expiry,
                })
            }
            (Some(AnnounceAs::Paid), None, false) if !signed => {
                Ok(How::Announce(Announce::Paid))
            }
            (None, Some(note), false) if !signed => SignedClaim::from_hex(note)
                .map(|note| How::Announce(Announce::With(note)))
                .map_err(|error| ApiError::BadRequest(format!("The note is {error}"))),
            (None, None, true) if !signed => Ok(How::Announce(Announce::Envelope)),
            _ => Err(ApiError::BadRequest(
                "Give only one of \"announce\", \"note\" and \"envelope\", and \"signature\" and \"expiry\" only with fast or private".to_string(),
            )),
        }
    }
}

/// The newest payloads of the pool's blocks that these routes and the
/// dashboard list.
const LATEST_MINED: usize = 20;

/// How long what the pool earned is told without reading it again. A read goes
/// through every payload ever mined, and anyone may ask a public node.
const INCOME_SPAN: Duration = Duration::from_secs(30);

/// The out-of-band service, as the API and the dashboard ask it.
#[derive(Clone)]
pub(crate) struct OutOfBand {
    pub(crate) max_inputs: usize,
    pub(crate) service: OutOfBandHandle,
    pub(crate) notes: NotesHandle,
    pub(crate) income: Income,
    /// The Tor proxy the wallets' relays are reached through, if any.
    pub(crate) wallet_relay_proxy: Option<String>,
    pub(crate) wizard: crate::api::dashboard::out_of_band::wizard::Sessions,
    pub(crate) walletconnect: crate::api::dashboard::out_of_band::walletconnect::Sessions,
    pub(crate) cashconnect: crate::api::dashboard::out_of_band::cashconnect::Sessions,
}

impl From<OutOfBandHandles> for OutOfBand {
    fn from(handles: OutOfBandHandles) -> Self {
        let OutOfBandHandles {
            max_inputs,
            service,
            notes,
            wallet_relay_proxy,
        } = handles;
        Self {
            max_inputs,
            service,
            notes,
            income: Income::default(),
            wallet_relay_proxy,
            wizard: Default::default(),
            walletconnect: Default::default(),
            cashconnect: Default::default(),
        }
    }
}

/// What the pool earned with these transactions, and when that was read.
#[derive(Clone, Default)]
pub(crate) struct Income(Arc<Mutex<Option<(Instant, PoolIncome)>>>);

impl Income {
    /// What the pool earned, as `chain` had it at most [`INCOME_SPAN`] ago.
    pub(crate) async fn read(&self, chain: &ChainStoreHandle) -> Result<PoolIncome, ApiError> {
        let mut known = Arc::clone(&self.0).lock_owned().await;
        let now = Instant::now();
        if let Some((read_at, income)) = &*known
            && now - *read_at < INCOME_SPAN
        {
            return Ok(income.clone());
        }
        let chain = chain.clone();
        // Whoever asked may leave before the read ends. It goes on all the
        // same, and whoever asks next waits for it instead of starting another.
        let read = spawn_blocking(move || {
            let income = chain.get_pool_income(LATEST_MINED).map_err(|error| {
                ApiError::ServerError(format!("Failed to read the pool's income: {error}"))
            })?;
            *known = Some((now, income.clone()));
            Ok(income)
        });
        read.await
            .map_err(|error| ApiError::ServerError(format!("Store read failed: {error}")))?
    }
}

/// What `GET /out_of_band` answers.
#[derive(Serialize)]
pub(crate) struct Status {
    /// The service's own figures.
    #[serde(flatten)]
    service: OutOfBandStatus,
    /// What it trades with the pool.
    notes: NotesStatus,
    /// What the pool earned with these transactions, as far as this node saw.
    pool: PoolIncome,
}

/// The routes that are the operator's alone.
pub(crate) fn operators_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/out_of_band", get(status).post(submit))
        .route("/out_of_band/quote", post(quote))
        .layer(DefaultBodyLimit::max(MAX_OUT_OF_BAND_REQUEST_BYTES))
}

fn service_of(state: &AppState) -> Result<&OutOfBand, ApiError> {
    state.out_of_band.as_ref().ok_or_else(|| {
        ApiError::ServiceUnavailable("the out-of-band service is off on this node".to_string())
    })
}

async fn submit(
    State(state): State<Arc<AppState>>,
    Json(request): Json<OutOfBandRequest>,
) -> Result<Json<Submitted>, ApiError> {
    let OutOfBand { service, notes, .. } = service_of(&state)?;
    let raw = raw(&request.transactions)?;
    let submitted = match request.how()? {
        How::Announce(announce) => notes.submit(raw, announce).await,
        How::Stay => service
            .submit(raw, Route::Local)
            .await
            .map(|accepted| Submitted {
                accepted,
                not_announced: None,
            }),
        How::Wallet {
            purpose,
            signature,
            expiry,
        } => {
            let network = state
                .app_config
                .cash_network
                .map(BitcoinCashNetwork::from_share_network)
                .ok_or_else(|| {
                    ApiError::BadRequest("This node has no Bitcoin Cash network set.".to_string())
                })?;
            let payload = Payload::from_raw(&raw).map_err(|error| not_taken(error.into()))?;
            let quote = service.quote(payload.clone()).await.map_err(not_taken)?;
            let claim = Claim {
                id: payload.id(),
                fee: quote.fee,
                size: u32::try_from(quote.size).unwrap_or(u32::MAX),
                expiry,
            };
            let note = SignedClaim::wallet(claim, purpose, &signature, network, notes.genesis())
                .map_err(|error| ApiError::BadRequest(format!("The signature is {error}")))?;
            notes.submit(raw, Announce::With(note)).await
        }
    };
    submitted.map(Json).map_err(not_taken)
}

async fn quote(
    State(state): State<Arc<AppState>>,
    Json(request): Json<QuoteRequest>,
) -> Result<Json<Quote>, ApiError> {
    let OutOfBand { service, .. } = service_of(&state)?;
    let payload =
        Payload::from_raw(&raw(&request.transactions)?).map_err(|error| not_taken(error.into()))?;
    service.quote(payload).await.map(Json).map_err(not_taken)
}

async fn status(State(state): State<Arc<AppState>>) -> Result<Json<Status>, ApiError> {
    let out_of_band = service_of(&state)?;
    let (service, notes) = tokio::join!(out_of_band.service.status(), out_of_band.notes.status());
    let (Some(service), Some(notes)) = (service, notes) else {
        return Err(ApiError::ServiceUnavailable(
            "the out-of-band service has stopped".to_string(),
        ));
    };
    let pool = out_of_band.income.read(&state.chain_store_handle).await?;
    Ok(Json(Status {
        service,
        notes,
        pool,
    }))
}

pub(crate) async fn mined(
    State(state): State<Arc<AppState>>,
) -> Result<Json<PoolIncome>, ApiError> {
    let income = &service_of(&state)?.income;
    income.read(&state.chain_store_handle).await.map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use bitcoin::{BlockHash, Txid};
    use p2poolv2_lib::store::found_block::FoundBlock;
    use p2poolv2_lib::store::mined_payload::MinedPayload;
    use p2poolv2_lib::test_utils::setup_test_chain_store_handle;

    /// `chipnet_note` of `docs/porting/vectors/out_of_band.json`.
    const NOTE: &str = concat!(
        "01004e30df8ee5cf27b01239e4f07d6698605b897c150f8697ce5af9a4d7c28f52d237",
        "101d000000000040dd0e0038130500201f88b22db2ec1fffd794db3592b00994a84929",
        "12ae5fcae4f5a508fefc9ed39c21aa35ed800248830af8e469923a10899f6741f22a13",
        "ed5393e12f6efbd55d4ed6b6a5667f48a2f0d24f49651542dc0719bb01c9",
    );

    fn request(json: &str) -> Result<OutOfBandRequest, serde_json::Error> {
        serde_json::from_str(json)
    }

    /// How a request with these fields beside its transactions announces
    /// them.
    fn announce(fields: &str) -> Result<How, String> {
        request(&format!(r#"{{"transactions": ["00"]{fields}}}"#))
            .map_err(|error| error.to_string())?
            .how()
            .map_err(|error| error.to_string())
    }

    #[test]
    fn a_transaction_stays_here_unless_the_request_announces_it() {
        assert_eq!(announce(""), Ok(How::Stay));
        assert_eq!(announce(r#", "envelope": false"#), Ok(How::Stay));
        assert_eq!(
            announce(r#", "announce": "paid""#),
            Ok(How::Announce(Announce::Paid))
        );
        let signature = r#", "signature": "sig", "expiry": 990"#;
        for (way, purpose) in [("fast", Purpose::Note), ("private", Purpose::Swap)] {
            let fields = format!(r#", "announce": "{way}"{signature}"#);
            assert_eq!(
                announce(&fields),
                Ok(How::Wallet {
                    purpose,
                    signature: "sig".to_string(),
                    expiry: 990,
                })
            );
        }
        // Fast and private need the miner's signature; no key on the node
        // signs instead.
        for way in ["fast", "private"] {
            let fields = format!(r#", "announce": "{way}""#);
            let error = announce(&fields).unwrap_err();
            assert!(error.contains("signature"), "{error}");
            let fields = format!(r#", "announce": "{way}", "signature": "sig""#);
            let error = announce(&fields).unwrap_err();
            assert!(error.contains("expiry"), "{error}");
        }
        assert_eq!(
            announce(&format!(r#", "note": "{NOTE}""#)),
            Ok(How::Announce(Announce::With(
                SignedClaim::from_hex(NOTE).unwrap()
            )))
        );
        assert_eq!(
            announce(r#", "envelope": true"#),
            Ok(How::Announce(Announce::Envelope))
        );
    }

    #[test]
    fn a_request_announces_in_one_way_at_most() {
        let note = format!(r#", "note": "{NOTE}""#);
        let fast = r#", "announce": "fast", "signature": "sig", "expiry": 990"#;
        let envelope = r#", "envelope": true"#;
        for fields in [
            format!("{note}{fast}"),
            format!("{note}{envelope}"),
            format!("{fast}{envelope}"),
            format!("{note}{fast}{envelope}"),
            r#", "announce": "paid", "signature": "sig", "expiry": 990"#.to_string(),
        ] {
            assert!(
                announce(&fields).unwrap_err().contains("only one of"),
                "{fields}"
            );
        }
    }

    #[test]
    fn a_request_with_a_bad_field_is_refused() {
        assert!(announce(r#", "note": "00""#).is_err());
        assert!(announce(r#", "note": "zz""#).is_err());
        assert!(announce(r#", "announce": "slow""#).is_err());
        assert!(announce(r#", "route": "note""#).is_err());
        let transactions = request(r#"{"transactions": ["00", "zz"]}"#)
            .unwrap()
            .transactions;
        assert!(raw(&transactions).is_err());
        assert_eq!(raw(&transactions[..1]).unwrap(), [[0]]);
    }

    /// A quote announces nothing, so a request that says how is a mistake.
    #[test]
    fn a_quote_takes_transactions_and_nothing_else() {
        let quote = |json: &str| serde_json::from_str::<QuoteRequest>(json);
        assert!(quote(r#"{"transactions": ["00"]}"#).is_ok());
        assert!(quote(r#"{"transactions": ["00"], "announce": "fast"}"#).is_err());
        assert!(quote("{}").is_err());
    }

    /// A block of the pool at `height` mined a payload.
    async fn mine(chain: &ChainStoreHandle, height: u32) {
        let block = BlockHash::from_byte_array([height as u8; 32]);
        let mined = MinedPayload {
            id: Txid::all_zeros(),
            fee: 25_000,
            size: 12_345,
            taken_at: height,
            mined_at: height,
            block,
        };
        let found = FoundBlock {
            bitcoin_height: u64::from(height),
            bitcoin_blockhash: block,
            share_blockhash: BlockHash::all_zeros(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "address".to_string(),
            effort: None,
        };
        chain.record_mined_payload(mined).await.unwrap();
        chain.record_accepted_found_block(found).await.unwrap();
    }

    /// How many payloads the pool mined, asked before it mines its second and
    /// again `later`.
    async fn payloads_after(later: Duration) -> [u64; 2] {
        let (chain, _folder) = setup_test_chain_store_handle(true).await;
        let income = Income::default();
        tokio::time::pause();
        mine(&chain, 1).await;
        let first = income.read(&chain).await.unwrap().payloads;
        mine(&chain, 2).await;
        tokio::time::advance(later).await;
        [first, income.read(&chain).await.unwrap().payloads]
    }

    #[tokio::test]
    async fn what_the_pool_earned_is_told_again_for_half_a_minute() {
        let later = INCOME_SPAN - Duration::from_millis(1);
        assert_eq!(payloads_after(later).await, [1, 1]);
    }

    #[tokio::test]
    async fn what_the_pool_earned_is_read_again_after_half_a_minute() {
        assert_eq!(payloads_after(INCOME_SPAN).await, [1, 2]);
    }

    /// The service's figures stay at the top level, where they were before
    /// there were notes.
    #[test]
    fn the_status_holds_every_part() {
        let status = serde_json::to_value(Status {
            service: OutOfBandStatus::default(),
            notes: NotesStatus::default(),
            pool: PoolIncome::default(),
        })
        .unwrap();
        assert_eq!(status["held"], 0);
        assert_eq!(status["notes"]["live"], 0);
        assert!(status["notes"].get("relayer_key").is_none());
        assert_eq!(status["pool"]["fees"], 0);
    }
}
