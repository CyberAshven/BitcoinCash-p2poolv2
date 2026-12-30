// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What visitors of a public node send from its page.
//!
//! They have no login, and every check takes this node's time. So it looks at
//! what one sends only once something answers for it ([`Announce::Visitor`]):
//! a line signed in the wallet of someone who mines in the pool, which is
//! free, what the transaction pays this node, or its envelope. Whoever sends
//! one with none of these reads what each would take.

use super::{Outcome, PAGE, Unpaid, answer, page, raw, read_pasted, soon, told};
use crate::api::dashboard::pages::out_of_band::Filled;
use crate::api::dashboard::{DashboardState, error_page};
use crate::api::error::ApiError;
use crate::api::server::{AppState, WebOptions};
use axum::extract::{DefaultBodyLimit, Form, FromRequest, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::bar::PoolBar;
use p2poolv2_lib::out_of_band::notes::{Announce, NotesHandle, RelayingStatus};
use p2poolv2_lib::out_of_band::payload::MAX_TRANSACTION_SIZE;
use p2poolv2_lib::out_of_band::service::Refused;
use p2poolv2_lib::out_of_band::voucher::Voucher;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::timeout;

/// Largest form a visitor may send: the largest transaction in hex, with the
/// line breaks it was copied with and a signature.
pub(crate) const MAX_VISIT_BYTES: usize = 5 * MAX_TRANSACTION_SIZE / 2;

/// Visitors' forms this node reads or answers at one time.
pub(crate) const MAX_VISITS: usize = 16;

/// How long a form may take to arrive, and then how long its answer may take.
pub(crate) const VISIT_WAIT: Duration = Duration::from_secs(30);

/// The room for visitors' forms.
#[derive(Clone)]
struct Visits(Arc<Semaphore>);

/// What a visitor's form sends.
#[derive(Debug, Deserialize)]
struct Visit {
    /// The signed transactions in hex, one after another.
    transactions: String,
    /// A wallet's signature of the line that vouches for them, or nothing.
    #[serde(default)]
    signature: String,
    /// The block that line ends with.
    until: Option<u32>,
    /// Ask for a WizardConnect wallet signature instead of a pasted one.
    #[serde(default)]
    wizard: Option<String>,
    /// Ask for a WalletConnect wallet signature instead of a pasted one.
    #[serde(default)]
    walletconnect: Option<String>,
    /// Ask for a CashConnect wallet signature instead of a pasted one.
    #[serde(default)]
    cashconnect: Option<String>,
}

/// What this node asks of its visitors.
pub(crate) struct Terms {
    pub(crate) network: BitcoinCashNetwork,
    /// Genesis share hash of this node's share chain.
    pub(crate) genesis: bitcoin::BlockHash,
    /// The height of the next block.
    pub(crate) next_height: u32,
    /// What a transaction must pay in it.
    pub(crate) bar: PoolBar,
    /// Whether another node of the pool is connected.
    pub(crate) has_peers: bool,
    /// Whether this node has counted the shares of the last week, without which
    /// it announces nothing for others.
    pub(crate) work_counted: bool,
    /// What this node announces for others; none when it does not.
    pub(crate) relaying: Option<RelayingStatus>,
}

/// [`PAGE`]'s route, for the side of the API that a public node opens to
/// anyone.
pub(crate) fn page_route() -> Router<Arc<DashboardState>> {
    Router::new()
        .route(PAGE, get(page).post(visit))
        .route(
            "/dashboard/transaction/wizard/{token}",
            get(super::wizard::status_page),
        )
        .route(
            "/dashboard/transaction/walletconnect/{token}",
            get(super::walletconnect::status_page),
        )
        .route(
            "/dashboard/transaction/cashconnect/{token}",
            get(super::cashconnect::status_page),
        )
        .layer(DefaultBodyLimit::max(MAX_VISIT_BYTES))
        .layer(Extension(Visits(Arc::new(Semaphore::new(MAX_VISITS)))))
}

/// Take what a visitor of a public node sends. The operator is a visitor here
/// too, signed in or not: a browser adds the login it holds to a form that
/// another site sends, which then gains nothing by it.
async fn visit(
    State(dashboard): State<Arc<DashboardState>>,
    Extension(web): Extension<WebOptions>,
    Extension(Visits(visits)): Extension<Visits>,
    request: Request,
) -> Response {
    if !web.public {
        return (
            StatusCode::FORBIDDEN,
            "This node is not public. Open its dashboard and send it from there.",
        )
            .into_response();
    }
    let state = &dashboard.app;
    let Ok(_visiting) = visits.try_acquire() else {
        let message = "Too many visitors are sending at once. Try again in a minute.";
        return error_page(state, ApiError::ServiceUnavailable(message.to_string()));
    };
    let visit = match read_form(request).await {
        Ok(visit) => visit,
        Err(message) => return error_page(state, ApiError::BadRequest(message)),
    };
    if visit.cashconnect.is_some() {
        let Some(out_of_band) = &state.out_of_band else {
            return error_page(
                state,
                ApiError::BadRequest("The out-of-band service is off on this node.".to_string()),
            );
        };
        let Some(network) = state
            .app_config
            .cash_network
            .map(BitcoinCashNetwork::from_share_network)
        else {
            return error_page(
                state,
                ApiError::BadRequest("This node has no Bitcoin Cash network set.".to_string()),
            );
        };
        return match super::cashconnect::start_visitor(out_of_band, &visit.transactions, network)
            .await
        {
            Ok(token) => crate::api::dashboard::connector_redirect(&format!(
                "/dashboard/transaction/cashconnect/{token}"
            )),
            Err(reason) => error_page(state, ApiError::BadRequest(reason)),
        };
    }
    if visit.walletconnect.is_some() {
        let Some(out_of_band) = &state.out_of_band else {
            return error_page(
                state,
                ApiError::BadRequest("The out-of-band service is off on this node.".to_string()),
            );
        };
        let Some(network) = state
            .app_config
            .cash_network
            .map(BitcoinCashNetwork::from_share_network)
        else {
            return error_page(
                state,
                ApiError::BadRequest("This node has no Bitcoin Cash network set.".to_string()),
            );
        };
        return match super::walletconnect::start_visitor(out_of_band, &visit.transactions, network)
            .await
        {
            Ok(token) => crate::api::dashboard::connector_redirect(&format!(
                "/dashboard/transaction/walletconnect/{token}"
            )),
            Err(reason) => error_page(state, ApiError::BadRequest(reason)),
        };
    }
    if visit.wizard.is_some() {
        let Some(out_of_band) = &state.out_of_band else {
            return error_page(
                state,
                ApiError::BadRequest("The out-of-band service is off on this node.".to_string()),
            );
        };
        let Some(network) = state
            .app_config
            .cash_network
            .map(BitcoinCashNetwork::from_share_network)
        else {
            return error_page(
                state,
                ApiError::BadRequest("This node has no Bitcoin Cash network set.".to_string()),
            );
        };
        return match super::wizard::start_visitor(out_of_band, &visit.transactions, network).await {
            Ok(token) => crate::api::dashboard::wizard_redirect(&token),
            Err(reason) => error_page(state, ApiError::BadRequest(reason)),
        };
    }
    let outcome = match &state.out_of_band {
        Some(out_of_band) => Some(visit.outcome(&out_of_band.notes).await),
        None => None,
    };
    let filled = visit.filled_after(outcome.as_ref());
    answer(&dashboard, &web, false, filled, outcome).await
}

/// The form in `request`, or what is wrong with it.
async fn read_form(request: Request) -> Result<Visit, String> {
    match timeout(VISIT_WAIT, Form::<Visit>::from_request(request, &())).await {
        Ok(Ok(Form(visit))) => Ok(visit),
        Ok(Err(rejection)) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => Err(format!(
            "This page takes {MAX_TRANSACTION_SIZE} bytes of transactions at once, and these are more. A P2Pool node of your own takes a larger package."
        )),
        Ok(Err(rejection)) => Err(rejection.body_text()),
        Err(_) => Err("It took too long to arrive. Send it again.".to_string()),
    }
}

impl Visit {
    /// The signature and the block its line ends with; none when nothing was
    /// signed.
    fn signed(&self) -> Option<(&str, u32)> {
        let signature = self.signature.trim();
        if signature.is_empty() {
            return None;
        }
        Some((signature, self.until?))
    }

    /// What this node says to it, if it can before the visitor has waited too
    /// long.
    async fn outcome(&self, notes: &NotesHandle) -> Outcome {
        let payload = match read_pasted(&self.transactions) {
            Ok(payload) => payload,
            Err(refused) => return Outcome::Refused(refused),
        };
        let signed = self.signed();
        let id = payload.id();
        let raw = raw(&payload);
        let unpaid = |reason: String| {
            Outcome::Unpaid(Unpaid {
                payload,
                is_signed: signed.is_some(),
                reason,
            })
        };
        let voucher = signed.map(|(signature, until)| Voucher::from_base64(signature, until));
        let voucher = match voucher.transpose() {
            Ok(voucher) => voucher,
            Err(why) => return unpaid(format!("it is {why}")),
        };
        let submitted = notes.submit(raw, Announce::Visitor(voucher));
        match timeout(VISIT_WAIT, submitted).await {
            Ok(Err(Refused::Unpaid(reason))) => unpaid(reason),
            Ok(answer) => told(id, answer.map_err(Refused::for_visitors)),
            Err(_) => Outcome::Waits { id, reason: None },
        }
    }

    /// What the form holds after `outcome`. A signature stays in it as long as
    /// sending the same again may help.
    fn filled_after(self, outcome: Option<&Outcome>) -> Filled {
        let voucher = match outcome {
            Some(
                Outcome::Waits { .. }
                | Outcome::Refused(Refused::NoVerdict { .. } | Refused::NotRelayed(_)),
            ) => self
                .signed()
                .map(|(signature, until)| (signature.to_string(), until)),
            _ => None,
        };
        let transactions = match outcome {
            Some(Outcome::Sent { .. }) => String::new(),
            _ => self.transactions,
        };
        Filled {
            transactions,
            voucher,
            ..Filled::default()
        }
    }
}

/// What this node asks of its visitors; `None` while it has no template, or no
/// time to say.
pub(super) async fn terms(state: &AppState) -> Option<Terms> {
    let notes_handle = &state.out_of_band.as_ref()?.notes;
    let genesis = notes_handle.genesis();
    let notes = soon(notes_handle.status()).await?;
    Some(Terms {
        network: BitcoinCashNetwork::from_share_network(state.app_config.cash_network?),
        genesis,
        next_height: notes.next_height,
        bar: notes.pool_bar?,
        has_peers: notes.peers > 0,
        work_counted: notes.work_counted,
        relaying: notes.relaying,
    })
}
