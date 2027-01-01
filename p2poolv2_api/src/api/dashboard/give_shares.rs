// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! "Give shares away", the dashboard's page that moves shares to another
//! address with a line of text signed in a wallet
//! (`docs/sharechain/signed-lines.md`).
//!
//! The owner ticks shares and names who gets them. This node writes the line,
//! finds the key that signed it, and hands the transaction to its pool of
//! share transactions. It never sees a key, and the signature is all that
//! moves the shares, so whoever may read the dashboard may use the page.
//!
//! The browser runs no script. What was ticked comes back in the form, and
//! this node looks up every share of it again.

use super::out_of_band::refuse_other_site;
use super::pages::give_shares::{Choice, GiveView, Sent, Signing, Step, give_shares};
use super::reload::Reload;
use super::{DashboardState, error_page, html, read_store, site};
use crate::api::endpoints::MAX_NUM_SHARES_IN_RESPONSE;
use crate::api::endpoints::share_address::owner_key;
use crate::api::endpoints::share_utxos::{Lookup, ShareOutput, listing, read_error, rights_at_tip};
use crate::api::error::ApiError;
use crate::api::server::AppState;
use axum::Router;
use axum::extract::rejection::FormRejection;
use axum::extract::{DefaultBodyLimit, Form, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use bitcoin::{Amount, OutPoint, Transaction, Txid};
use p2poolv2_lib::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
use p2poolv2_lib::address::bch_share::{BchShareAddress, CashAddrType, encode_cashaddr};
use p2poolv2_lib::address::share_owner::ShareOwner;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::node::actor::ShareTransactionSubmitError;
use p2poolv2_lib::out_of_band::voucher::{key_hash_of, signature_from_base64};
use p2poolv2_lib::shares::bch_message_spend::{
    LineChain, MessageAction, ShareCoin, UnsignedMessageSpend, is_signed_as_a_line,
};
use p2poolv2_lib::shares::bch_script::p2pkh_hash;
use p2poolv2_lib::shares::bch_trade::Coin;
use p2poolv2_lib::shares::transaction_pool::TransactionSource;
use std::sync::Arc;
use tower_http::csrf::CsrfLayer;

/// The page, and where its form goes.
pub(crate) const PAGE: &str = "/dashboard/give";

/// Shares one page lists, and the most that one line gives away.
pub(crate) const SHARES_A_PAGE: usize = MAX_NUM_SHARES_IN_RESPONSE as usize;

/// Seconds until the page looks again whether a share carries the gift.
const LOOK_AGAIN_SECONDS: u32 = 10;

/// Largest form: an output for each share of a page, two addresses and a
/// signature.
const MAX_FORM_BYTES: usize = 16 * 1024;

/// [`PAGE`]'s route. A form can be sent from any website, so one that was is
/// refused.
pub(crate) fn page_route() -> Router<Arc<DashboardState>> {
    Router::new()
        .route(PAGE, get(page).post(give))
        .layer(DefaultBodyLimit::max(MAX_FORM_BYTES))
        .layer(CsrfLayer::new().with_rejection_response(refuse_other_site))
}

/// The names and values that an address or a form carries. A list, because
/// every share ticked has the same name.
type Fields = Vec<(String, String)>;

/// What a visitor asks for.
#[derive(Debug, PartialEq, Eq)]
struct Order {
    /// The address that owns the shares.
    from: String,
    /// The newest share to list. Without it that is the newest that can move.
    newest: Option<u32>,
    /// Whether to tick every share listed.
    ticks_all: bool,
    /// The outputs of the shares ticked.
    ticked: Vec<OutPoint>,
    /// The address that gets them.
    to: String,
    /// The wallet's signature of the line, in base64, or nothing.
    signature: String,
    /// The id of a transaction sent from here before, or nothing.
    sent: String,
}

impl Order {
    fn read(fields: &Fields) -> Result<Self, ApiError> {
        let field = |name: &str| {
            fields
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.trim().to_string())
                .unwrap_or_default()
        };
        let ticked = fields
            .iter()
            .filter(|(key, _)| key == "share")
            .map(|(_, value)| value.parse())
            .collect::<Result<_, _>>()
            .map_err(|error| ApiError::BadRequest(format!("Invalid share: {error}")))?;
        Ok(Self {
            from: field("from"),
            newest: field("newest").parse().ok(),
            ticks_all: !field("all").is_empty(),
            ticked,
            to: field("to"),
            signature: field("signature"),
            sent: field("sent"),
        })
    }
}

/// The page before a button is pressed.
async fn page(
    State(dashboard): State<Arc<DashboardState>>,
    uri: Uri,
    headers: HeaderMap,
    Query(fields): Query<Fields>,
) -> Response {
    let state = &dashboard.app;
    let look_again = Reload::in_place(LOOK_AGAIN_SECONDS, &uri, &headers);
    open(state, &fields, look_again)
        .await
        .unwrap_or_else(|error| error_page(state, error))
}

/// What a button of the form does.
async fn give(
    State(dashboard): State<Arc<DashboardState>>,
    form: Result<Form<Fields>, FormRejection>,
) -> Response {
    let state = &dashboard.app;
    let answered = match form {
        Ok(Form(fields)) => answer(state, &fields).await,
        Err(rejection) => Err(ApiError::BadRequest(rejection.body_text())),
    };
    answered.unwrap_or_else(|error| error_page(state, error))
}

/// What the page's address asks for. It names no single share to give, nor who
/// gets them: whoever made a link could have chosen both. It says `look_again`
/// while a gift waits for its share.
async fn open(
    state: &Arc<AppState>,
    fields: &Fields,
    look_again: Reload,
) -> Result<Response, ApiError> {
    let order = Order {
        ticked: Vec::new(),
        to: String::new(),
        ..Order::read(fields)?
    };
    let chain = line_chain(state)?;
    if !order.sent.is_empty() {
        return follow(state, chain, &order, look_again).await;
    }
    if order.from.is_empty() {
        return Ok(reply(state, &order, Step::Ask, None));
    }
    match owner_key(&order.from, chain.network.share_network()) {
        Ok(owner) => choose(state, &order, owner, None).await,
        //* The reason repeats the address, and a link can bring any words as one.
        Err(_) => {
            let trouble = format!(
                "That is not an address that can own shares on {}: check it for a mistyped \
                 character, or ask the wallet for a regular receiving address (q...).",
                site(state).network
            );
            Ok(reply(state, &order, Step::Ask, Some(trouble)))
        }
    }
}

/// The line for what was ticked, or what to change first.
async fn answer(state: &Arc<AppState>, fields: &Fields) -> Result<Response, ApiError> {
    let order = Order::read(fields)?;
    let chain = line_chain(state)?;
    let owner = match owner_key(&order.from, chain.network.share_network()) {
        Ok(owner) => owner,
        Err(reason) => return Ok(reply(state, &order, Step::Ask, Some(reason))),
    };
    match sign(state, chain, &order, owner).await {
        Err(ApiError::BadRequest(reason)) => choose(state, &order, owner, Some(reason)).await,
        answered => answered,
    }
}

/// `step` as the page shows it, below the `trouble` with what was asked for.
fn reply(state: &AppState, order: &Order, step: Step, trouble: Option<String>) -> Response {
    let status = match trouble {
        Some(_) => StatusCode::BAD_REQUEST,
        None => StatusCode::OK,
    };
    let page = give_shares(&GiveView {
        site: site(state),
        from: order.from.clone(),
        trouble,
        step,
    });
    (status, html(page)).into_response()
}

/// The share chain this node writes lines for.
fn line_chain(state: &AppState) -> Result<LineChain, ApiError> {
    let share_network = state.app_config.cash_network.ok_or_else(|| {
        ApiError::NotFound("Only a Bitcoin Cash node has shares to give away".to_string())
    })?;
    let genesis = state
        .chain_store_handle
        .get_genesis_blockhash()
        .ok_or_else(|| {
            ApiError::ServiceUnavailable("This node has no share chain yet, retry shortly".into())
        })?;
    Ok(LineChain {
        network: BitcoinCashNetwork::from_share_network(share_network),
        genesis,
    })
}

/// The version of the share chain while it takes no signed lines yet.
async fn version_without_lines(state: &Arc<AppState>) -> Result<Option<u32>, ApiError> {
    let tip = read_store(state, |state| {
        state.chain_store_handle.get_chain_tip_header()
    })
    .await?
    .map_err(read_error)?;
    let version = tip.share_version;
    Ok((!version.carries_signed_lines()).then_some(version.version))
}

/// The shares of `owner` to choose from, as `order` left them.
async fn choose(
    state: &Arc<AppState>,
    order: &Order,
    owner: [u8; 20],
    trouble: Option<String>,
) -> Result<Response, ApiError> {
    let version_without_lines = version_without_lines(state).await?;
    let rights = rights_at_tip(state).await?;
    let next_height = rights.anchor_height.saturating_add(1);
    let newest_that_can_move =
        next_height.saturating_sub(ChainDepths::BITCOIN_CASH.coinbase_maturity as u32);
    let newest = order.newest.unwrap_or(newest_that_can_move);
    let lookup = Lookup::Holder {
        holder: ShareOwner::CashP2pkh(owner),
        newest_height: newest,
        limit: SHARES_A_PAGE + 1,
    };
    let listed = listing(state, rights, lookup).await?;
    let (shares, older) = first_page(listed.outputs);
    let ticked = match order.ticks_all {
        true => shares.iter().map(|share| share.outpoint.clone()).collect(),
        false => order.ticked.iter().map(OutPoint::to_string).collect(),
    };
    let step = Step::Choose(Choice {
        total: listed.total,
        shares,
        older,
        newest,
        next_height,
        ticked,
        to: order.to.clone(),
        version_without_lines,
    });
    Ok(reply(state, order, step, trouble))
}

/// The shares that one page lists, out of `outputs` with one more than that,
/// and the height from which the next page goes on.
fn first_page(mut outputs: Vec<ShareOutput>) -> (Vec<ShareOutput>, Option<u32>) {
    let rest = outputs.split_off(outputs.len().min(SHARES_A_PAGE));
    let older = rest
        .first()
        .and_then(|output| output.payout_right.as_ref())
        .map(|right| right.share_height);
    (outputs, older)
}

/// The line that gives the shares ticked in `order` away, or where to follow
/// them once `owner`'s signature of it is in the form.
async fn sign(
    state: &Arc<AppState>,
    chain: LineChain,
    order: &Order,
    owner: [u8; 20],
) -> Result<Response, ApiError> {
    let refused = |reason: &str| ApiError::BadRequest(reason.to_string());
    if version_without_lines(state).await?.is_some() {
        return Err(refused("This share chain takes no signed lines yet."));
    }
    if order.ticked.is_empty() {
        return Err(refused("Tick the shares to give away."));
    }
    if order.ticked.len() > SHARES_A_PAGE {
        return Err(ApiError::BadRequest(format!(
            "At most {SHARES_A_PAGE} shares go into one line."
        )));
    }
    if order.to.is_empty() {
        return Err(refused("Say who gets the shares."));
    }
    let share_network = chain.network.share_network();
    let receiver = owner_key(&order.to, share_network).map_err(ApiError::BadRequest)?;
    if receiver == owner {
        return Err(refused("The shares belong to this address already."));
    }
    let coins = coins_to_give(state, order, owner).await?;
    let unsigned =
        UnsignedMessageSpend::new(MessageAction::Give { to: receiver }, &coins, Amount::ZERO)
            .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    let line = unsigned.line(&chain);
    let trouble = match order.signature.as_str() {
        "" => None,
        signature => match signed(&unsigned, &line, owner, signature) {
            Ok(transaction) => match send(state, transaction).await? {
                Ok(txid) => return Ok(Redirect::to(&format!("{PAGE}?sent={txid}")).into_response()),
                Err(reason) => Some(reason),
            },
            Err(reason) => Some(reason),
        },
    };
    let in_a_wallet = |key: [u8; 20]| {
        encode_cashaddr(
            share_network.payout_prefix(),
            CashAddrType::PayToPublicKeyHash,
            &key,
        )
    };
    let step = Step::Sign(Signing {
        heights: coins.iter().map(|coin| coin.height).collect(),
        shares: order.ticked.iter().map(OutPoint::to_string).collect(),
        to: BchShareAddress::new(share_network, receiver).encode(),
        to_in_a_wallet: in_a_wallet(receiver),
        sign_with: in_a_wallet(owner),
        line,
        signature: order.signature.clone(),
        newest: order.newest,
    });
    Ok(reply(state, order, step, trouble))
}

/// The shares ticked in `order`, if `owner` can give all of them away now.
async fn coins_to_give(
    state: &AppState,
    order: &Order,
    owner: [u8; 20],
) -> Result<Vec<ShareCoin>, ApiError> {
    let rights = rights_at_tip(state).await?;
    let next_height = rights.anchor_height.saturating_add(1);
    let chosen = Lookup::Chosen {
        holder: ShareOwner::CashP2pkh(owner),
        outpoints: order.ticked.clone(),
    };
    let listed = listing(state, rights, chosen).await?;
    listed
        .outputs
        .iter()
        .zip(&order.ticked)
        .map(|(output, outpoint)| coin_to_give(output, *outpoint, next_height))
        .collect::<Result<_, _>>()
        .map_err(ApiError::BadRequest)
}

/// The share on `outpoint` for a line, or why it cannot be given away in the
/// share at `next_height`.
fn coin_to_give(
    output: &ShareOutput,
    outpoint: OutPoint,
    next_height: u32,
) -> Result<ShareCoin, String> {
    let height = output
        .height_to_move(next_height)
        .map_err(|obstacle| format!("The share on {outpoint} cannot move: it is {obstacle}."))?;
    Ok(ShareCoin {
        coin: Coin {
            outpoint,
            value: Amount::from_sat(output.units),
        },
        height,
    })
}

/// The transaction with the wallet's `signature`, or why that does not count
/// as `owner`'s signature of `line`.
fn signed(
    unsigned: &UnsignedMessageSpend,
    line: &str,
    owner: [u8; 20],
    signature: &str,
) -> Result<Transaction, String> {
    let signature = signature_from_base64(signature)
        .map_err(|error| format!("This is not the signature of a wallet: {error}."))?;
    if key_hash_of(&signature, line) != Some(owner) {
        return Err(
            "The address that owns the shares did not sign this line. Copy the whole line and \
             choose the address below in your wallet."
                .to_string(),
        );
    }
    if !signature.compressed {
        return Err(
            "The key of this address is in long form, and only a key in short form can sign a \
             line. Such shares still move with a transaction signature."
                .to_string(),
        );
    }
    Ok(unsigned.signed(&signature))
}

/// Hand `transaction` to this node's pool, which checks it as every node does,
/// and say why if it is refused.
async fn send(
    state: &Arc<AppState>,
    transaction: Transaction,
) -> Result<Result<Txid, String>, ApiError> {
    let submitted = read_store(state, move |state| {
        state
            .node_handle
            .submit_share_transaction(transaction, TransactionSource::Visitor)
    })
    .await?;
    match submitted {
        Ok(outcome) => Ok(Ok(outcome.txid())),
        Err(ShareTransactionSubmitError::Rejected(rejection)) => {
            Ok(Err(format!("This node did not take it: {rejection}.")))
        }
        Err(error @ ShareTransactionSubmitError::NoPool) => {
            Err(ApiError::ServiceUnavailable(error.to_string()))
        }
    }
}

/// What became of the transaction whose id `order` names.
async fn follow(
    state: &Arc<AppState>,
    chain: LineChain,
    order: &Order,
    look_again: Reload,
) -> Result<Response, ApiError> {
    let txid: Txid = order
        .sent
        .parse()
        .map_err(|error| ApiError::BadRequest(format!("Invalid transaction id: {error}")))?;
    let sent = read_store(state, move |state| look_up(state, chain, &txid, look_again)).await??;
    Ok(reply(state, order, Step::Sent(sent), None))
}

/// Where the share transaction `txid` is, as far as this node knows. The page
/// has to `look_again` as long as it waits.
fn look_up(
    state: &AppState,
    chain: LineChain,
    txid: &Txid,
    look_again: Reload,
) -> Result<Sent, ApiError> {
    let store = &state.chain_store_handle;
    //* The pool first: a transaction goes from there into a share, so one that
    //* does so in between is not missed in both.
    let waits = state.node_handle.holds_share_transaction(txid);
    let carrier = store
        .get_confirmed_block_for_txid(txid)
        .map_err(read_error)?;
    let Some((share, height)) = carrier else {
        return Ok(match waits {
            true => Sent::Waits(look_again),
            false => Sent::Unknown,
        });
    };
    let tip_height = store.get_tip_height().map_err(read_error)?;
    let transaction = store
        .store_handle()
        .store()
        .get_tx(txid)
        .map_err(read_error)?;
    Ok(Sent::Carried {
        share: share.to_string(),
        height,
        shares_above: tip_height.unwrap_or(height).saturating_sub(height),
        moved: moved_by(&transaction).map(|(count, receiver)| {
            let to = BchShareAddress::new(chain.network.share_network(), receiver);
            (count, to.encode())
        }),
    })
}

/// How many shares `transaction` moved with a signed line, and the key that
/// has them now. `None` for any other transaction, and for shares that went
/// into the trade contract.
fn moved_by(transaction: &Transaction) -> Option<(usize, [u8; 20])> {
    let first = transaction.output.first()?;
    let receiver = p2pkh_hash(first.script_pubkey.as_bytes())?;
    is_signed_as_a_line(transaction).then_some((transaction.output.len(), *receiver))
}

#[cfg(test)]
mod tests;
