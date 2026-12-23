// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What visitors of a public node send from "Get a transaction mined", over
//! HTTP.

use super::out_of_band::{
    LOGIN, TRANSACTION, build_state_with_offer, credentials, post_to, routes,
};
use super::*;
use crate::api::dashboard::out_of_band::PAGE;
use crate::api::dashboard::out_of_band::visit::{MAX_VISIT_BYTES, MAX_VISITS, VISIT_WAIT};
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::SecretKey;
use bitcoin::{NetworkKind, PrivateKey};
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::bar::Route;
use p2poolv2_lib::out_of_band::envelope::{Commit, Note};
use p2poolv2_lib::out_of_band::offer::Offer;
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::service::{
    Accepted, Fate, News, OutOfBandCmd, Placed, Settled, Tip,
};
use p2poolv2_lib::out_of_band::voucher;
use p2poolv2_lib::shares::bch_trade::TradeKey;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::{JoinHandle, JoinSet};

/// The height of the next block, and where a line signed before it ends.
const NEXT: u32 = 960_005;
const UNTIL: u32 = 960_995;

/// A signature of Bitcoin Cash Node 29.2.0, of a line that has nothing to do
/// with [`TRANSACTION`].
const SIGNATURE: &str = "ID%2F%2FpdUMtExuClYLZ8TosMxBbeBg%2Fe%2FgsLNe21YvEvbRZry4POAulvoMjumwuDD%2BWJc5bWSBxupukRHTfqF95%2Fo%3D";

/// A public node that announces for whoever mines.
struct PublicNode {
    state: Arc<AppState>,
    /// What the service is asked for.
    requests: UnboundedReceiver<OutOfBandCmd>,
    news: News,
    _folders: [tempfile::TempDir; 2],
}

impl PublicNode {
    /// The node once it has a template, after a block with these `commits`.
    async fn new(commits: Vec<Commit>) -> Self {
        let secret = SecretKey::from_slice(&[7; 32]).unwrap();
        let key = TradeKey::new(PrivateKey::new(secret, NetworkKind::Test));
        let offer = Offer {
            swaps: true,
            price: None,
        };
        let (state, requests, news, folders) =
            build_state_with_offer(Some(LOGIN), offer, Some(key)).await;
        news.tip.send_replace(Some(Tip {
            next_height: NEXT,
            reward: 312_500_000,
            interval: Duration::from_secs(600),
            commits,
        }));
        let notes = &state.out_of_band.as_ref().unwrap().notes;
        while notes.status().await.unwrap().next_height == 0 {
            tokio::task::yield_now().await;
        }
        Self {
            state,
            requests,
            news,
            _folders: folders,
        }
    }

    /// The node after a block with the envelope of [`payload`].
    async fn with_envelope() -> Self {
        Self::new(vec![Commit {
            note: Note {
                id: payload().id(),
                size: payload().size() as u32,
                expiry: NEXT + 100,
            },
            burned: 1_000,
            block: BlockHash::all_zeros(),
            height: NEXT - 1,
        }])
        .await
    }
}

fn payload() -> Payload {
    Payload::from_joined(&hex::decode(TRANSACTION).unwrap()).unwrap()
}

/// The form with [`TRANSACTION`] in it and these other `fields`.
fn form(fields: &str) -> String {
    format!("transactions={TRANSACTION}{fields}")
}

/// What a visitor who sends `body` to the node with this `state` gets.
async fn visit(state: &Arc<AppState>, body: String) -> (StatusCode, String, HeaderMap) {
    post_to(routes(state, public()), PAGE, &[], Body::from(body)).await
}

/// Run `visiting` until it has waited [`VISIT_WAIT`], on a paused clock, and
/// see that it answers then and not before.
async fn wait_for(
    visiting: JoinHandle<(StatusCode, String, HeaderMap)>,
) -> (StatusCode, String, HeaderMap) {
    // The clock counts in milliseconds.
    let step = Duration::from_millis(1);
    tokio::time::advance(VISIT_WAIT - step).await;
    tokio::task::yield_now().await;
    assert!(!visiting.is_finished());
    tokio::time::advance(2 * step).await;
    visiting.await.unwrap()
}

/// A body that never comes.
fn silence() -> Body {
    Body::from_stream(tokio_stream::pending::<Result<Vec<u8>, std::io::Error>>())
}

#[tokio::test]
async fn a_visitor_gets_a_form_of_their_own() {
    let node = PublicNode::new(Vec::new()).await;
    let (status, page, headers) = get_with(&node.state, PAGE, public()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(page.contains(r#"action="/dashboard/transaction""#));
    assert!(page.contains("You mine in this pool: free"));
    assert!(!page.contains("Waiting for a block"));
    assert!(!page.contains("<script"));
}

#[tokio::test]
async fn what_nothing_answers_for_gets_a_line_to_sign_and_no_check() {
    let mut node = PublicNode::new(Vec::new()).await;
    let (status, page, headers) = visit(&node.state, form("")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(page.contains("It is not sent yet."));
    let line = voucher::text(BitcoinCashNetwork::Chipnet, &payload().id(), UNTIL);
    assert!(page.contains(&line));
    // It stays in the box, to be sent again with the signature.
    assert!(page.contains(&format!(">{TRANSACTION}</textarea>")));
    assert!(node.requests.try_recv().is_err());
}

#[tokio::test]
async fn a_signature_of_someone_without_shares_names_their_address() {
    let mut node = PublicNode::new(Vec::new()).await;
    let fields = format!("&signature={SIGNATURE}&until={UNTIL}");
    let (_, page, _) = visit(&node.state, form(&fields)).await;
    assert!(page.contains("The signature does not count."));
    assert!(page.contains("Signed by bchtest:q"));
    assert!(page.contains("has no share in the last week"));
    assert!(node.requests.try_recv().is_err());
}

#[tokio::test]
async fn what_is_no_signature_says_what_is_wrong_with_it() {
    let node = PublicNode::new(Vec::new()).await;
    let fields = format!("&signature=hello&until={UNTIL}");
    let (_, page, _) = visit(&node.state, form(&fields)).await;
    assert!(page.contains("The signature does not count."));
    assert!(page.contains("It is not base64"));
}

#[tokio::test]
async fn an_empty_signature_is_none() {
    let node = PublicNode::new(Vec::new()).await;
    let fields = format!("&signature=+&until={UNTIL}");
    let (_, page, _) = visit(&node.state, form(&fields)).await;
    assert!(page.contains("It is not sent yet."));
}

#[tokio::test]
async fn what_an_envelope_names_is_checked_and_announced() {
    let PublicNode {
        state,
        mut requests,
        news,
        _folders,
    } = PublicNode::with_envelope().await;
    tokio::spawn(async move {
        let Some(OutOfBandCmd::Submit {
            payload,
            route: Route::Envelope,
            is_for_pool: true,
            ..
        }) = requests.recv().await
        else {
            panic!("the visit asked the service for something else");
        };
        let accepted = Accepted {
            id: payload.id(),
            txids: vec![payload.id()],
            size: payload.size(),
            fee: 900_000,
            bar: 800_000,
            pool_bar: 800_000,
            check_ms: 3,
            placed: Placed::Held,
        };
        let settled = Settled {
            id: payload.id(),
            fate: Fate::Accepted(accepted),
        };
        news.settled.send(settled).unwrap();
    });
    let (status, page, _) = visit(&state, form("")).await;
    assert_eq!(status, StatusCode::OK);
    // No other node is connected.
    assert!(page.contains("Only this node has it for now."));
    assert!(!page.contains(TRANSACTION));
}

#[tokio::test]
async fn a_check_that_takes_long_keeps_nobody_waiting() {
    let mut node = PublicNode::with_envelope().await;
    tokio::time::pause();
    let state = Arc::clone(&node.state);
    let fields = format!("&signature={SIGNATURE}&until={UNTIL}");
    let visiting = tokio::spawn(async move { visit(&state, form(&fields)).await });
    let asked = node.requests.recv().await;
    assert!(matches!(asked, Some(OutOfBandCmd::Submit { .. })));
    let (status, page, _) = wait_for(visiting).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("It waits for its turn."));
    // Both are there to be sent again.
    assert!(page.contains(&format!(">{TRANSACTION}</textarea>")));
    assert!(page.contains(r#"<input type="hidden" name="until" value="960995">"#));
}

#[tokio::test]
async fn the_login_makes_no_operator_of_a_visitor() {
    let mut node = PublicNode::new(Vec::new()).await;
    let login = credentials();
    let headers = [("authorization", login.as_str())];
    let body = Body::from(form("&way=local"));
    let app = routes(&node.state, public());
    let (status, page, _) = post_to(app, PAGE, &headers, body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("It is not sent yet."));
    assert!(node.requests.try_recv().is_err());
}

#[tokio::test]
async fn a_node_that_is_not_public_takes_nothing_from_visitors() {
    let mut node = PublicNode::with_envelope().await;
    let login = credentials();
    let headers = [("authorization", login.as_str())];
    let app = routes(&node.state, WebOptions::default());
    let (status, _, _) = post_to(app, PAGE, &headers, Body::from(form(""))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(node.requests.try_recv().is_err());
}

#[tokio::test]
async fn a_node_with_the_service_off_takes_nothing_from_visitors() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, page, _) = visit(&state, form("")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("its out-of-band service is off"));
}

/// A form of `size` bytes with nothing but digits in its box.
fn form_of(size: usize) -> String {
    let name = "transactions=";
    format!("{name}{}", "0".repeat(size - name.len()))
}

#[tokio::test]
async fn the_largest_form_is_read() {
    let node = PublicNode::new(Vec::new()).await;
    let (status, page, _) = visit(&node.state, form_of(MAX_VISIT_BYTES)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("This is not a transaction to mine."));
}

#[tokio::test]
async fn a_form_a_byte_larger_is_refused() {
    let node = PublicNode::new(Vec::new()).await;
    let (status, page, _) = visit(&node.state, form_of(MAX_VISIT_BYTES + 1)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("This page takes 1000000 bytes of transactions at once"));
}

#[tokio::test]
async fn a_form_that_does_not_arrive_is_given_up() {
    let node = PublicNode::new(Vec::new()).await;
    tokio::time::pause();
    let app = routes(&node.state, public());
    let visiting = tokio::spawn(post_to(app, PAGE, &[], silence()));
    tokio::task::yield_now().await;
    let (status, page, _) = wait_for(visiting).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("It took too long to arrive."));
}

/// The routes of `node` while `count` visitors are sending.
async fn routes_with_visitors(node: &PublicNode, count: usize) -> (Router, JoinSet<()>) {
    let app = routes(&node.state, public());
    let mut visitors = JoinSet::new();
    for _ in 0..count {
        let sending = post_to(app.clone(), PAGE, &[], silence());
        visitors.spawn(async move {
            sending.await;
        });
    }
    // Each runs until it waits for its body.
    for _ in 0..count {
        tokio::task::yield_now().await;
    }
    (app, visitors)
}

#[tokio::test]
async fn the_last_visitor_there_is_room_for_is_served() {
    let node = PublicNode::new(Vec::new()).await;
    let (app, _visitors) = routes_with_visitors(&node, MAX_VISITS - 1).await;
    let (status, _, _) = post_to(app, PAGE, &[], Body::from(form(""))).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_visitor_more_than_there_is_room_for_is_turned_away() {
    let node = PublicNode::new(Vec::new()).await;
    let (app, mut visitors) = routes_with_visitors(&node, MAX_VISITS).await;
    let (status, page, _) = post_to(app.clone(), PAGE, &[], Body::from(form(""))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(page.contains("Too many visitors are sending at once."));
    // There is room again once they are gone.
    visitors.shutdown().await;
    let (status, _, _) = post_to(app, PAGE, &[], Body::from(form(""))).await;
    assert_eq!(status, StatusCode::OK);
}
