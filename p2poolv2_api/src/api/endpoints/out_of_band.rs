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
//! The answer to a submission is the service's: taken, with the fee, the
//! bar it cleared and where it went (`placed`: `held`, or `waiting` for
//! room), or refused with the reason. No verdict yet (no template, the node
//! did not answer) is a 503: the service keeps the transaction and checks it
//! again with the next template, unless the reason says to send it again.
//!
//! A transaction stays on this node unless the request says how the pool
//! hears of it, in one of these ways:
//!
//! - `"announce": "fast"`: this node signs a note for it with its share key
//!   (`[out_of_band] share_key_path`).
//! - `"announce": "private"`: another miner's node announces it with that
//!   miner's key, asked with a request this node's share key signs. This node
//!   does not hold it (`placed`: `with_relayer`); the status says how far it
//!   has come, under `notes.sent_through_relayers`.
//! - `"announce": "paid"`: the same for a transaction that pays another
//!   miner's price (`notes.relayers`) in one of its outputs. It needs no
//!   share key.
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
use axum::{Json, extract::State};
use p2poolv2_lib::out_of_band::OutOfBandHandles;
use p2poolv2_lib::out_of_band::bar::Route;
use p2poolv2_lib::out_of_band::held::DEFAULT_MAX_HELD_BYTES;
use p2poolv2_lib::out_of_band::note::SignedClaim;
use p2poolv2_lib::out_of_band::notes::{Announce, NotesStatus, Submitted};
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::service::{OutOfBandStatus, Quote, Refused};
use p2poolv2_lib::store::mined_payload::PoolIncome;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Largest request body the route reads: the held store's default size in
/// hex, and room for the JSON around it.
pub(crate) const MAX_OUT_OF_BAND_REQUEST_BYTES: usize = 2 * DEFAULT_MAX_HELD_BYTES as usize + 4096;

/// How this node announces a transaction.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AnnounceAs {
    /// With a note signed by its own share key.
    Fast,
    /// With the note of another miner, who is asked with this node's key.
    Private,
    /// With the note of another miner, whom the transactions pay.
    Paid,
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
    /// How the pool hears of the transactions; `None` when they stay on
    /// this node.
    fn announce(&self) -> Result<Option<Announce>, ApiError> {
        match (self.announce, self.note.as_deref(), self.envelope) {
            (None, None, false) => Ok(None),
            (Some(announce), None, false) => Ok(Some(match announce {
                AnnounceAs::Fast => Announce::Fast,
                AnnounceAs::Private => Announce::Private,
                AnnounceAs::Paid => Announce::Paid,
            })),
            (None, Some(note), false) => SignedClaim::from_hex(note)
                .map(|note| Some(Announce::With(note)))
                .map_err(|error| ApiError::BadRequest(format!("The note is {error}"))),
            (None, None, true) => Ok(Some(Announce::Envelope)),
            _ => Err(ApiError::BadRequest(
                "Give only one of \"announce\", \"note\" and \"envelope\"".to_string(),
            )),
        }
    }
}

/// The service's own figures, and under `notes` what it trades with the
/// pool.
#[derive(Default, Serialize)]
pub(crate) struct Figures {
    #[serde(flatten)]
    pub(crate) service: OutOfBandStatus,
    pub(crate) notes: NotesStatus,
}

impl Figures {
    /// What the service of `handles` reports, between two checks; `None`
    /// once it has stopped.
    pub(crate) async fn read(handles: &OutOfBandHandles) -> Option<Self> {
        let (service, notes) = tokio::join!(handles.service.status(), handles.notes.status());
        Some(Self {
            service: service?,
            notes: notes?,
        })
    }
}

/// The newest payloads of the pool's blocks that these routes and the
/// dashboard list.
pub(crate) const LATEST_MINED: usize = 20;

/// What `GET /out_of_band` answers.
#[derive(Serialize)]
pub(crate) struct Status {
    #[serde(flatten)]
    figures: Figures,
    /// What the pool earned with these transactions, as far as this node saw.
    pool: PoolIncome,
}

fn handles(state: &AppState) -> Result<&OutOfBandHandles, ApiError> {
    state.out_of_band.as_ref().ok_or_else(|| {
        ApiError::ServiceUnavailable("the out-of-band service is off on this node".to_string())
    })
}

pub(crate) async fn submit(
    State(state): State<Arc<AppState>>,
    Json(request): Json<OutOfBandRequest>,
) -> Result<Json<Submitted>, ApiError> {
    let OutOfBandHandles { service, notes } = handles(&state)?;
    let raw = raw(&request.transactions)?;
    let submitted = match request.announce()? {
        Some(announce) => notes.submit(raw, announce).await,
        None => service
            .submit(raw, Route::Local)
            .await
            .map(|accepted| Submitted {
                accepted,
                not_announced: None,
            }),
    };
    submitted.map(Json).map_err(not_taken)
}

pub(crate) async fn quote(
    State(state): State<Arc<AppState>>,
    Json(request): Json<QuoteRequest>,
) -> Result<Json<Quote>, ApiError> {
    let OutOfBandHandles { service, .. } = handles(&state)?;
    let payload =
        Payload::from_raw(&raw(&request.transactions)?).map_err(|error| not_taken(error.into()))?;
    service.quote(payload).await.map(Json).map_err(not_taken)
}

pub(crate) async fn status(State(state): State<Arc<AppState>>) -> Result<Json<Status>, ApiError> {
    let figures = Figures::read(handles(&state)?).await.ok_or_else(|| {
        ApiError::ServiceUnavailable("the out-of-band service has stopped".to_string())
    })?;
    let pool = pool_income(&state)?;
    Ok(Json(Status { figures, pool }))
}

pub(crate) async fn mined(
    State(state): State<Arc<AppState>>,
) -> Result<Json<PoolIncome>, ApiError> {
    handles(&state)?;
    pool_income(&state).map(Json)
}

fn pool_income(state: &AppState) -> Result<PoolIncome, ApiError> {
    state
        .chain_store_handle
        .get_pool_income(LATEST_MINED)
        .map_err(|error| {
            ApiError::ServerError(format!("Failed to read the pool's income: {error}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `chipnet_note_compressed_key` of
    /// `docs/porting/vectors/out_of_band.json`.
    const NOTE: &str = concat!(
        "01004e30df8ee5cf27b01239e4f07d6698605b897c150f8697ce5af9a4d7c28f52d2",
        "37101d000000000040dd0e0038130500",
        "035f64993ccb4044a005e82ba07e78b2815a6a17aa7d5ad62fd59d519778072483",
        "9e634773ea79ecabd07b570208003b55d53c5712d278dba37fb24d7fbfb66afd",
        "c1a3461e26a58cfa6e32b17ecdc3cbf3bf2d11ea9ee8ad90005c7f85f30b7b76",
    );

    fn request(json: &str) -> Result<OutOfBandRequest, serde_json::Error> {
        serde_json::from_str(json)
    }

    /// How a request with these fields beside its transactions announces
    /// them.
    fn announce(fields: &str) -> Result<Option<Announce>, String> {
        request(&format!(r#"{{"transactions": ["00"]{fields}}}"#))
            .map_err(|error| error.to_string())?
            .announce()
            .map_err(|error| error.to_string())
    }

    #[test]
    fn a_transaction_stays_here_unless_the_request_announces_it() {
        assert_eq!(announce(""), Ok(None));
        assert_eq!(announce(r#", "envelope": false"#), Ok(None));
        for (way, expected) in [
            ("fast", Announce::Fast),
            ("private", Announce::Private),
            ("paid", Announce::Paid),
        ] {
            let fields = format!(r#", "announce": "{way}""#);
            assert_eq!(announce(&fields), Ok(Some(expected)));
        }
        assert_eq!(
            announce(&format!(r#", "note": "{NOTE}""#)),
            Ok(Some(Announce::With(SignedClaim::from_hex(NOTE).unwrap())))
        );
        assert_eq!(
            announce(r#", "envelope": true"#),
            Ok(Some(Announce::Envelope))
        );
    }

    #[test]
    fn a_request_announces_in_one_way_at_most() {
        let note = format!(r#", "note": "{NOTE}""#);
        let fast = r#", "announce": "fast""#;
        let envelope = r#", "envelope": true"#;
        for fields in [
            format!("{note}{fast}"),
            format!("{note}{envelope}"),
            format!("{fast}{envelope}"),
            format!("{note}{fast}{envelope}"),
        ] {
            assert!(announce(&fields).unwrap_err().contains("only one of"));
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

    /// The service's figures stay at the top level, where they were before
    /// there were notes.
    #[test]
    fn the_status_holds_every_part() {
        let status = serde_json::to_value(Status {
            figures: Figures::default(),
            pool: PoolIncome::default(),
        })
        .unwrap();
        assert_eq!(status["held"], 0);
        assert_eq!(status["notes"]["live"], 0);
        assert!(status["notes"].get("own_key").is_none());
        assert_eq!(status["pool"]["fees"], 0);
    }
}
