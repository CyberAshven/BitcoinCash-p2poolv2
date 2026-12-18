// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `POST /out_of_band`: hand this node a transaction, or a package of them,
//! that consensus allows but default relay refuses. The node's out-of-band
//! service checks it, prices it and mines it in this node's templates for
//! its own fee (`p2poolv2_lib::out_of_band`, `docs/out-of-band/`). `GET
//! /out_of_band` reports what the service holds.
//!
//! The answer to a submission is the service's: taken, with the fee, the
//! bar it cleared and where it went (`placed`: `held`, or `waiting` for
//! room), or refused with the reason. No verdict yet (no template, the node
//! did not answer) is a 503: the service keeps the transaction and checks it
//! again with the next template, unless the reason says to send it again.
//!
//! With `"envelope": true` the transaction came in an envelope: a commit in
//! the newest block must name it and claim its size, and it is priced at
//! the envelope's bar. Its bytes are late once the next block is found.

use crate::api::error::ApiError;
use crate::api::server::AppState;
use axum::{Json, extract::State};
use p2poolv2_lib::out_of_band::bar::Route;
use p2poolv2_lib::out_of_band::held::DEFAULT_MAX_HELD_BYTES;
use p2poolv2_lib::out_of_band::service::{Accepted, OutOfBandHandle, OutOfBandStatus, Refused};
use serde::Deserialize;
use std::sync::Arc;

/// Largest request body the route reads: the held store's default size in
/// hex, and room for the JSON around it.
pub(crate) const MAX_OUT_OF_BAND_REQUEST_BYTES: usize = 2 * DEFAULT_MAX_HELD_BYTES as usize + 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutOfBandRequest {
    /// The signed transactions, consensus serialized, in hex, parent first.
    transactions: Vec<String>,
    /// Whether they came in an envelope, rather than from this node's
    /// operator.
    #[serde(default)]
    envelope: bool,
}

impl OutOfBandRequest {
    /// The way the transactions came in.
    fn route(&self) -> Route {
        if self.envelope {
            Route::Envelope
        } else {
            Route::Local
        }
    }
}

fn service(state: &AppState) -> Result<&OutOfBandHandle, ApiError> {
    state.out_of_band.as_ref().ok_or_else(|| {
        ApiError::ServiceUnavailable("the out-of-band service is off on this node".to_string())
    })
}

pub(crate) async fn submit(
    State(state): State<Arc<AppState>>,
    Json(request): Json<OutOfBandRequest>,
) -> Result<Json<Accepted>, ApiError> {
    let service = service(&state)?;
    let raw = request
        .transactions
        .iter()
        .enumerate()
        .map(|(index, hex)| {
            hex::decode(hex.trim()).map_err(|error| {
                ApiError::BadRequest(format!("Transaction {index} is not hex: {error}"))
            })
        })
        .collect::<Result<Vec<Vec<u8>>, ApiError>>()?;
    match service.submit(raw, request.route()).await {
        Ok(accepted) => Ok(Json(accepted)),
        Err(refused @ Refused::NoVerdict(_)) => {
            Err(ApiError::ServiceUnavailable(refused.to_string()))
        }
        Err(refused) => Err(ApiError::BadRequest(refused.to_string())),
    }
}

pub(crate) async fn status(
    State(state): State<Arc<AppState>>,
) -> Result<Json<OutOfBandStatus>, ApiError> {
    service(&state)?.status().await.map(Json).ok_or_else(|| {
        ApiError::ServiceUnavailable("the out-of-band service has stopped".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(json: &str) -> Result<OutOfBandRequest, serde_json::Error> {
        serde_json::from_str(json)
    }

    #[test]
    fn a_request_is_local_unless_it_says_envelope() {
        assert_eq!(
            request(r#"{"transactions": ["00"]}"#).unwrap().route(),
            Route::Local
        );
        assert_eq!(
            request(r#"{"transactions": ["00"], "envelope": false}"#)
                .unwrap()
                .route(),
            Route::Local
        );
        assert_eq!(
            request(r#"{"transactions": ["00"], "envelope": true}"#)
                .unwrap()
                .route(),
            Route::Envelope
        );
        assert!(request(r#"{"transactions": ["00"], "route": "note"}"#).is_err());
    }
}
