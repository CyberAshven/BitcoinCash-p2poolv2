// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! "Get a transaction mined", the dashboard's page for the out-of-band
//! service (`docs/out-of-band/`): paste a transaction that nodes do not pass
//! on, see what it has to pay, and send it to the pool.
//!
//! It sends through the same service as `POST /out_of_band`
//! ([`crate::api::endpoints::out_of_band`]). The operator's form is at
//! [`FORM`], behind the node's login: this node checks whatever it sends, and
//! announces it as the button says. On a public node anyone can open [`PAGE`],
//! whose form needs no login and gets less ([`visit`]). Either says what became
//! of a transaction sent before when its address ends with `?id=` and the id.

use super::history::{block_interval_seconds, pool_hashrate};
use super::pages::out_of_band::{ExtraFees, Filled, Reader, TransactionView};
use super::{
    DashboardState, error_page, html, network_hashrate_or_sample, pages, pool_hashrate_or_sample,
    read_store, site, unix_now,
};
use crate::api::auth::is_operator;
use crate::api::endpoints::out_of_band::{MAX_OUT_OF_BAND_REQUEST_BYTES, OutOfBand};
use crate::api::error::ApiError;
use crate::api::server::{AppState, WebOptions};
use axum::extract::rejection::FormRejection;
use axum::extract::{DefaultBodyLimit, Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use bitcoin::Txid;
use bitcoin::consensus::serialize;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::bar::Route;
use p2poolv2_lib::out_of_band::envelope::Note;
use p2poolv2_lib::out_of_band::note::{Claim, Purpose, SignedClaim};
use p2poolv2_lib::out_of_band::notes::book::OWN_NOTE_BLOCKS;
use p2poolv2_lib::out_of_band::notes::{Announce, NotesHandle, NotesStatus, Submitted};
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::rules::DEFAULT_MAX_INPUTS;
use p2poolv2_lib::out_of_band::service::{OutOfBandHandle, Quote, Refused};
use p2poolv2_lib::store::mined_payload::PoolIncome;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;
use tower_http::csrf::{CsrfLayer, ProtectionError};
use tracing::warn;

pub(crate) mod cashconnect;
pub(crate) mod connector;
pub(crate) mod login;
pub(crate) mod visit;
pub(crate) mod walletconnect;
pub(crate) mod wizard;

/// The page.
pub(crate) const PAGE: &str = "/dashboard/transaction";

/// The page with the operator's form, and where that form goes.
pub(crate) const FORM: &str = "/dashboard/transaction/send";

/// How long a page waits for each answer of the service. It answers between
/// two checks, and one check may take longer than a reader waits.
const FIGURES_WAIT: Duration = Duration::from_millis(500);

/// How the pool is to hear of a transaction: the button pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Way {
    /// Another miner announces it, against a wallet-signed request.
    Private,
    /// This node announces it with the miner's wallet-signed ticket.
    Fast,
    /// The miner it pays announces it.
    Paid,
    /// The commit of its envelope announced it.
    Envelope,
    /// Nobody hears of it.
    Local,
}

impl Way {
    /// The ways that do not sign a ticket in the miner's wallet.
    fn announce(self) -> Option<Announce> {
        match self {
            Self::Private | Self::Fast => None,
            Self::Paid => Some(Announce::Paid),
            Self::Envelope => Some(Announce::Envelope),
            Self::Local => None,
        }
    }
}

/// What the page's address asks for.
#[derive(Debug, Deserialize)]
struct Asked {
    /// The id of a transaction sent before.
    id: Option<String>,
}

/// What the operator's form sends.
#[derive(Debug, Default, Deserialize)]
struct Pasted {
    /// The signed transactions in hex, one after another.
    transactions: String,
    /// How to send them; none only checks them.
    way: Option<Way>,
    /// The wallet signature of the line for [`Way::Fast`].
    #[serde(default)]
    signature_fast: String,
    /// The wallet signature of the line for [`Way::Private`].
    #[serde(default)]
    signature_private: String,
    /// Ask for a WizardConnect wallet signature: `fast` or `private`.
    #[serde(default)]
    wizard: Option<String>,
    /// Ask for a WalletConnect wallet signature: `fast` or `private`.
    #[serde(default)]
    walletconnect: Option<String>,
    /// Ask for a CashConnect wallet signature: `fast` or `private`.
    #[serde(default)]
    cashconnect: Option<String>,
}

/// What came of the last button pressed.
#[derive(Debug, Clone)]
pub(crate) enum Outcome {
    /// They were checked and not sent.
    Checked(Checked),
    /// They were sent: the operator said how. A visitor did not, nor does
    /// whoever looks again.
    Sent {
        way: Option<Way>,
        submitted: Submitted,
    },
    /// A fast or private send needs the miner's wallet signature, and it was
    /// missing or malformed. The quote stays on the page so the line can be
    /// signed and sent again.
    BadSignature { checked: Checked, reason: String },
    /// No miner can take them, or not now.
    Refused(Refused),
    /// A visitor sent them, and nothing answers for them.
    Unpaid(Unpaid),
    /// They are here and not checked yet: `reason` says why, if the service
    /// had the time to.
    Waits { id: Txid, reason: Option<String> },
    /// Someone asks for a transaction that this node knows nothing of.
    Unknown,
}

/// What a sender chooses a way in by.
#[derive(Debug, Clone)]
pub(crate) struct Checked {
    pub(crate) quote: Quote,
    /// What an envelope's commit says; none before the first template.
    pub(crate) commit: Option<Note>,
    /// Whether they pay a miner who announces for that.
    pub(crate) pays_a_miner: bool,
}

/// What a visitor sent with nothing behind it.
#[derive(Debug, Clone)]
pub(crate) struct Unpaid {
    pub(crate) payload: Payload,
    /// Whether a signature came with it.
    pub(crate) is_signed: bool,
    /// Why this node did not look at it.
    pub(crate) reason: String,
}

/// [`FORM`]'s route, for the side of the API behind the login. A form can be
/// sent from any web page, and a browser adds the login it holds, so one sent
/// from elsewhere is refused.
pub(crate) fn form_route() -> Router<Arc<DashboardState>> {
    Router::new()
        .route(FORM, get(page).post(send))
        .layer(DefaultBodyLimit::max(MAX_OUT_OF_BAND_REQUEST_BYTES))
        .layer(CsrfLayer::new().with_rejection_response(refuse_other_site))
}

/// What a form gets that another website sent.
pub(crate) fn refuse_other_site(_error: ProtectionError) -> Response {
    (
        StatusCode::FORBIDDEN,
        "This form was not sent from this node's own page. Open the dashboard and send it from there. Behind a reverse proxy, the proxy has to pass on the Host header.",
    )
        .into_response()
}

/// The page before a button is pressed, with what became of the transaction its
/// address asks for.
async fn page(
    State(dashboard): State<Arc<DashboardState>>,
    Extension(web): Extension<WebOptions>,
    Query(asked): Query<Asked>,
    headers: HeaderMap,
) -> Response {
    let state = &dashboard.app;
    let is_operator = is_operator(state, &web, &headers);
    let outcome = match (&state.out_of_band, asked.id) {
        (Some(out_of_band), Some(id)) => Some(look(&out_of_band.notes, &id, is_operator).await),
        _ => None,
    };
    answer(&dashboard, &web, is_operator, Filled::default(), outcome).await
}

/// What became of the transaction `id`, as far as this node tells its operator
/// or a visitor.
async fn look(notes: &NotesHandle, id: &str, is_operator: bool) -> Outcome {
    let Ok(id) = id.trim().parse::<Txid>() else {
        return Outcome::Unknown;
    };
    match timeout(FIGURES_WAIT, notes.look(id)).await {
        Ok(Some(answer)) if is_operator => told(id, answer),
        Ok(Some(answer)) => told(id, answer.map_err(Refused::for_visitors)),
        Ok(None) => Outcome::Unknown,
        Err(_) => Outcome::Waits { id, reason: None },
    }
}

/// What the service told of the transaction `id`.
fn told(id: Txid, answer: Result<Submitted, Refused>) -> Outcome {
    match answer {
        Ok(submitted) => Outcome::Sent {
            way: None,
            submitted,
        },
        Err(Refused::NoVerdict { reason, kept: true }) => Outcome::Waits {
            id,
            reason: Some(reason),
        },
        Err(refused) => Outcome::Refused(refused),
    }
}

/// What the service answers, if it has the time before a page is due.
async fn soon<T>(answer: impl Future<Output = Option<T>>) -> Option<T> {
    timeout(FIGURES_WAIT, answer).await.ok().flatten()
}

/// Check what was pasted, or send it when the button says how.
async fn send(
    State(dashboard): State<Arc<DashboardState>>,
    Extension(web): Extension<WebOptions>,
    pasted: Result<Form<Pasted>, FormRejection>,
) -> Response {
    let state = &dashboard.app;
    let Form(pasted) = match pasted {
        Ok(pasted) => pasted,
        Err(rejection) => {
            return error_page(state, ApiError::BadRequest(rejection.body_text()));
        }
    };
    let network = state
        .app_config
        .cash_network
        .map(BitcoinCashNetwork::from_share_network);
    if let Some(choice) = pasted.cashconnect.as_deref() {
        let Some(out_of_band) = &state.out_of_band else {
            return error_page(
                state,
                ApiError::BadRequest("The out-of-band service is off on this node.".to_string()),
            );
        };
        let Some(network) = network else {
            return error_page(
                state,
                ApiError::BadRequest("This node has no Bitcoin Cash network set.".to_string()),
            );
        };
        return match cashconnect::start_operator(out_of_band, &pasted.transactions, choice, network)
            .await
        {
            Ok(token) => crate::api::dashboard::connector_redirect(&format!(
                "/dashboard/transaction/cashconnect/{token}"
            )),
            Err(reason) => error_page(state, ApiError::BadRequest(reason)),
        };
    }
    if let Some(choice) = pasted.walletconnect.as_deref() {
        let Some(out_of_band) = &state.out_of_band else {
            return error_page(
                state,
                ApiError::BadRequest("The out-of-band service is off on this node.".to_string()),
            );
        };
        let Some(network) = network else {
            return error_page(
                state,
                ApiError::BadRequest("This node has no Bitcoin Cash network set.".to_string()),
            );
        };
        return match walletconnect::start_operator(
            out_of_band,
            &pasted.transactions,
            choice,
            network,
        )
        .await
        {
            Ok(token) => crate::api::dashboard::connector_redirect(&format!(
                "/dashboard/transaction/walletconnect/{token}"
            )),
            Err(reason) => error_page(state, ApiError::BadRequest(reason)),
        };
    }
    if let Some(choice) = pasted.wizard.as_deref() {
        let Some(out_of_band) = &state.out_of_band else {
            return error_page(
                state,
                ApiError::BadRequest("The out-of-band service is off on this node.".to_string()),
            );
        };
        let Some(network) = network else {
            return error_page(
                state,
                ApiError::BadRequest("This node has no Bitcoin Cash network set.".to_string()),
            );
        };
        return match wizard::start_operator(out_of_band, &pasted.transactions, choice, network)
            .await
        {
            Ok(token) => crate::api::dashboard::wizard_redirect(&token),
            Err(reason) => error_page(state, ApiError::BadRequest(reason)),
        };
    }
    let outcome = match (&state.out_of_band, network) {
        (Some(out_of_band), Some(network)) => Some(
            outcome(out_of_band, &pasted, network)
                .await
                .unwrap_or_else(Outcome::Refused),
        ),
        (Some(_), None) => {
            return error_page(
                state,
                ApiError::BadRequest("This node has no Bitcoin Cash network set.".to_string()),
            );
        }
        (None, _) => None,
    };
    let is_sent = matches!(outcome, Some(Outcome::Sent { .. }));
    let keep_signatures = matches!(outcome, Some(Outcome::BadSignature { .. }));
    let filled = Filled {
        transactions: if is_sent {
            String::new()
        } else {
            pasted.transactions
        },
        voucher: None,
        fast_signature: if keep_signatures {
            pasted.signature_fast
        } else {
            String::new()
        },
        private_signature: if keep_signatures {
            pasted.signature_private
        } else {
            String::new()
        },
    };
    answer(&dashboard, &web, true, filled, outcome).await
}

/// What the service says to `pasted`.
async fn outcome(
    out_of_band: &OutOfBand,
    pasted: &Pasted,
    network: BitcoinCashNetwork,
) -> Result<Outcome, Refused> {
    let OutOfBand { service, notes, .. } = out_of_band;
    let payload = read_pasted(&pasted.transactions)?;
    let Some(way) = pasted.way else {
        let quote = service.quote(payload.clone()).await?;
        let notes = notes.status().await.unwrap_or_default();
        return Ok(Outcome::Checked(Checked {
            commit: commit(&payload, &notes),
            pays_a_miner: pays_a_miner(&payload, &notes),
            quote,
        }));
    };
    if matches!(way, Way::Fast | Way::Private) {
        return signed_out(service, notes, &payload, pasted, way, network).await;
    }
    let submitted = match way.announce() {
        Some(announce) => notes.submit(raw(&payload), announce).await?,
        None => Submitted {
            accepted: service.submit(raw(&payload), Route::Local).await?,
            not_announced: None,
        },
    };
    Ok(Outcome::Sent {
        way: Some(way),
        submitted,
    })
}

/// Send a transaction with the ticket its miner signed in their wallet: a
/// note for [`Way::Fast`], or a request for another miner for [`Way::Private`].
async fn signed_out(
    service: &OutOfBandHandle,
    notes: &NotesHandle,
    payload: &Payload,
    pasted: &Pasted,
    way: Way,
    network: BitcoinCashNetwork,
) -> Result<Outcome, Refused> {
    let status = notes.status().await.ok_or_else(|| Refused::NoVerdict {
        reason: "the out-of-band service has stopped".to_string(),
        kept: false,
    })?;
    if status.next_height == 0 {
        return Err(Refused::NoVerdict {
            reason: "there is no template yet".to_string(),
            kept: false,
        });
    }
    let quote = service.quote(payload.clone()).await?;
    let commit = commit_at(payload, status.next_height);
    let checked = Checked {
        quote: quote.clone(),
        commit: Some(commit),
        pays_a_miner: pays_a_miner(payload, &status),
    };
    let claim = Claim {
        id: payload.id(),
        fee: quote.fee,
        size: u32::try_from(quote.size).unwrap_or(u32::MAX),
        expiry: commit.expiry,
    };
    let (purpose, signature) = match way {
        Way::Fast => (Purpose::Note, pasted.signature_fast.trim()),
        Way::Private => (Purpose::Swap, pasted.signature_private.trim()),
        _ => unreachable!("only fast and private sign a ticket"),
    };
    if signature.is_empty() {
        return Ok(Outcome::BadSignature {
            checked,
            reason: "the signature is missing".to_string(),
        });
    }
    let note = match SignedClaim::wallet(claim, purpose, signature, network, notes.genesis()) {
        Ok(note) => note,
        Err(reason) => return Ok(Outcome::BadSignature { checked, reason }),
    };
    let submitted = notes.submit(raw(payload), Announce::With(note)).await?;
    Ok(Outcome::Sent {
        way: Some(way),
        submitted,
    })
}

/// The transactions of `payload`, each serialized.
fn raw(payload: &Payload) -> Vec<Vec<u8>> {
    payload.transactions().iter().map(serialize).collect()
}

/// The transactions in `text`: hex, however its lines are broken.
fn read_pasted(text: &str) -> Result<Payload, Refused> {
    let digits: String = text.split_whitespace().collect();
    let bytes =
        hex::decode(digits).map_err(|error| Refused::NotAPayload(format!("not hex: {error}")))?;
    Ok(Payload::from_joined(&bytes)?)
}

/// What the commit of `payload`'s envelope says, if it is sent now.
fn commit(payload: &Payload, notes: &NotesStatus) -> Option<Note> {
    (notes.next_height > 0).then(|| commit_at(payload, notes.next_height))
}

/// What the commit of `payload`'s envelope says when the next block is at
/// `next_height`.
pub(crate) fn commit_at(payload: &Payload, next_height: u32) -> Note {
    Note {
        id: payload.id(),
        size: u32::try_from(payload.size()).unwrap_or(u32::MAX),
        expiry: next_height + OWN_NOTE_BLOCKS,
    }
}

/// Whether `payload` pays a connected miner to announce it.
fn pays_a_miner(payload: &Payload, notes: &NotesStatus) -> bool {
    notes
        .relayers
        .iter()
        .filter_map(|relayer| relayer.price.as_ref())
        .any(|price| price.is_met_by(payload))
}

/// The page with its form `filled` in, and what came of the last one.
async fn answer(
    dashboard: &DashboardState,
    web: &WebOptions,
    is_operator: bool,
    filled: Filled,
    outcome: Option<Outcome>,
) -> Response {
    let state = &dashboard.app;
    let reader = if is_operator {
        Reader::Operator {
            is_public: web.public,
        }
    } else {
        Reader::Visitor(visit::terms(state).await.map(Box::new))
    };
    let network = state
        .app_config
        .cash_network
        .map(BitcoinCashNetwork::from_share_network);
    let genesis = state
        .out_of_band
        .as_ref()
        .map(|out_of_band| out_of_band.notes.genesis());
    let page = html(pages::out_of_band::transaction(&TransactionView {
        site: site(state),
        pool_block_every: pool_block_every(dashboard).await,
        extra_fees: extra_fees(state, is_operator).await,
        max_inputs: state
            .out_of_band
            .as_ref()
            .map_or(DEFAULT_MAX_INPUTS, |out_of_band| out_of_band.max_inputs),
        network,
        genesis,
        reader,
        filled,
        outcome,
    }));
    // It holds what was pasted.
    ([(header::CACHE_CONTROL, "no-store")], page).into_response()
}

/// Seconds from one block of the pool to the next, on average, at the
/// hashrates known now.
async fn pool_block_every(dashboard: &DashboardState) -> Option<f64> {
    let state = &dashboard.app;
    let now = unix_now();
    let (pool, interval) = read_store(state, move |state| {
        (pool_hashrate(state, now), block_interval_seconds(state))
    })
    .await
    .ok()?;
    let samples = dashboard.history.samples();
    let difficulty = state.tracker_handle.get_network_difficulty();
    let network = network_hashrate_or_sample(difficulty, &samples, interval)?;
    let pool = pool_hashrate_or_sample(pool, &samples).filter(|pool| *pool > 0.0)?;
    Some(interval * (network / pool).max(1.0))
}

/// What out-of-band transactions bring in; `None` when the service is off.
/// What it holds is the operator's to see.
pub(super) async fn extra_fees(state: &Arc<AppState>, is_operator: bool) -> Option<ExtraFees> {
    let out_of_band = state.out_of_band.as_ref()?;
    // The service is silent during a check, and the notes are not.
    let (service, notes) = if is_operator {
        tokio::join!(
            soon(out_of_band.service.status()),
            soon(out_of_band.notes.status())
        )
    } else {
        (None, None)
    };
    let income = out_of_band.income.read(&state.chain_store_handle).await;
    let income = income.unwrap_or_else(|error| {
        warn!("Dashboard could not read the pool's extra fees: {error}");
        PoolIncome::default()
    });
    Some(ExtraFees {
        income,
        service,
        notes,
    })
}
