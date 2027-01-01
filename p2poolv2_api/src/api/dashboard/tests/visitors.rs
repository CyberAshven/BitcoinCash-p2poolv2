// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What visitors of a public node send from "Get a transaction mined", over
//! HTTP.

use super::out_of_band::{
    LOGIN, TRANSACTION, build_counted_state, build_state_with_offer, credentials, post_to, routes,
    share_key, silence,
};
use super::*;
use crate::api::dashboard::out_of_band::connector::JobStatus;
use crate::api::dashboard::out_of_band::visit::{MAX_VISIT_BYTES, MAX_VISITS, VISIT_WAIT};
use crate::api::dashboard::out_of_band::{Outcome, PAGE, cashconnect, walletconnect, wizard};
use crate::api::endpoints::out_of_band::OutOfBand;
use bitcoin::hashes::Hash;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::OutOfBandHandles;
use p2poolv2_lib::out_of_band::bar::Route;
use p2poolv2_lib::out_of_band::envelope::{Commit, Note};
use p2poolv2_lib::out_of_band::offer::Offer;
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::service::{
    Accepted, Fate, News, OutOfBandCmd, Placed, Refused, Settled, Tip,
};
use p2poolv2_lib::out_of_band::voucher;
use p2poolv2_lib::test_utils::{SocksRequest, TestSocksProxy};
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
        let offer = Offer {
            swaps: true,
            price: None,
        };
        let (state, requests, news, folders) =
            build_state_with_offer(Some(LOGIN), offer, Some(share_key())).await;
        news.tip.send_replace(Some(Tip {
            next_height: NEXT,
            reward: 312_500_000,
            interval: Duration::from_secs(600),
            largest_payload: 31_998_919,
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

/// The address of the page that says what became of the transaction `id`.
fn address_of(id: &str) -> String {
    format!("{PAGE}?id={id}")
}

/// What the node with this `state` says later of the transaction `id`.
async fn look(state: &Arc<AppState>, id: &str) -> String {
    let (status, page, _) = get_with(state, &address_of(id), public()).await;
    assert_eq!(status, StatusCode::OK);
    page
}

#[tokio::test]
async fn a_visitor_gets_a_form_of_their_own() {
    let node = PublicNode::new(Vec::new()).await;
    let (status, page, headers) = get_with(&node.state, PAGE, public()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(page.contains(r##"action="/dashboard/transaction#answer""##));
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
    let genesis = node.state.out_of_band.as_ref().unwrap().notes.genesis();
    let line = voucher::text(BitcoinCashNetwork::Chipnet, genesis, &payload().id(), UNTIL);
    assert!(page.contains(&line));
    // It stays in the box, to be sent again with the signature.
    assert!(page.contains(&format!(">{TRANSACTION}</textarea>")));
    assert!(page.contains("name=\"wizard\" value=\"1\""));
    assert!(page.contains("name=\"walletconnect\" value=\"1\""));
    assert!(page.contains("name=\"cashconnect\" value=\"1\""));
    assert!(page.contains("Sign with WizardConnect"));
    assert!(page.contains("Sign with WalletConnect"));
    assert!(page.contains("Sign with CashConnect"));
    assert!(!page.contains("<script"));
    assert!(node.requests.try_recv().is_err());
}

#[tokio::test]
async fn a_visitor_wallet_connection_waits_for_the_share_count() {
    for field in ["&walletconnect=1", "&cashconnect=1"] {
        let node = PublicNode::new(Vec::new()).await;
        let out_of_band = node.state.out_of_band.as_ref().unwrap();
        let (status, page, headers) = visit(&node.state, form(field)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(page.contains("counting the shares"), "{page}");
        assert!(!headers.contains_key(header::LOCATION));
        let start = if field.contains("walletconnect") {
            crate::api::dashboard::out_of_band::walletconnect::start_visitor(
                out_of_band,
                TRANSACTION,
                BitcoinCashNetwork::Chipnet,
            )
            .await
        } else {
            crate::api::dashboard::out_of_band::cashconnect::start_visitor(
                out_of_band,
                TRANSACTION,
                BitcoinCashNetwork::Chipnet,
            )
            .await
        };
        assert!(start.unwrap_err().contains("counting the shares"));
    }
}

/// A node that hides its IP address asks its Tor proxy for the relays, by
/// name, and connects to none of them itself.
#[tokio::test]
async fn visitor_wallet_connector_sessions_are_created_and_fail_without_a_relay() {
    let mut proxy = TestSocksProxy::start(None, false).await;
    let node = PublicNode::new(Vec::new()).await;
    let running = node.state.out_of_band.clone().unwrap();
    let out_of_band = OutOfBand::from(OutOfBandHandles {
        max_inputs: running.max_inputs,
        service: running.service,
        notes: running.notes,
        wallet_relay_proxy: Some(proxy.address.clone()),
    });
    let network = BitcoinCashNetwork::Chipnet;
    let asked_for = |relay: &str| SocksRequest {
        address_type: 3,
        host: relay.as_bytes().to_vec(),
        port: 443,
        username: None,
    };

    let token = wizard::start_visitor_for_test(&out_of_band, network)
        .await
        .unwrap();
    let job = out_of_band.wizard.get(&token).await.unwrap();
    assert!(matches!(job.status(), JobStatus::Pairing { uri, .. } if uri.starts_with("wiz:")));
    assert_eq!(proxy.next_request().await, asked_for("relay.riften.net"));
    assert_eq!(
        proxy.next_request().await,
        asked_for("relay.cauldron.quest")
    );

    let token = walletconnect::start_visitor_for_test(&out_of_band, network)
        .await
        .unwrap();
    let jobs = out_of_band.walletconnect.jobs();
    let job = jobs.get(&token).await.unwrap();
    assert!(matches!(job.status(), JobStatus::Pairing { uri, .. } if uri.starts_with("wc:")));
    assert_eq!(
        proxy.next_request().await,
        asked_for("relay.walletconnect.org")
    );

    let token = cashconnect::start_visitor_for_test(&out_of_band, network)
        .await
        .unwrap();
    let jobs = out_of_band.cashconnect.jobs();
    let job = jobs.get(&token).await.unwrap();
    assert!(
        matches!(job.status(), JobStatus::Pairing { uri, .. } if uri.starts_with("bch-cc-v1:"))
    );
    assert_eq!(proxy.next_request().await, asked_for("nostr.infra.cash"));
    let failed = jobs.end_of(&token).await;
    assert!(
        matches!(&failed, JobStatus::Failed { reason } if reason.ends_with("this node's Tor proxy did not connect to it")),
        "{failed:?}"
    );
}

/// The operator's wallet stays connected for later tickets. A visitor gets a
/// code to connect their own.
#[tokio::test]
async fn a_visitor_does_not_meet_the_operators_wallet() {
    let ((state, _requests, news, _folders), _silent_proxy) =
        build_counted_state(Some(LOGIN), Offer::default(), None).await;
    news.tip.send_replace(Some(Tip {
        next_height: NEXT,
        reward: 312_500_000,
        interval: Duration::from_secs(600),
        largest_payload: 31_998_919,
        commits: Vec::new(),
    }));
    let service = state.out_of_band.as_ref().unwrap();
    while service.notes.status().await.unwrap().next_height == 0 {
        tokio::task::yield_now().await;
    }
    service.wizard.keep_for_test().await;
    service.walletconnect.keep_for_test().await;
    service.cashconnect.keep_for_test().await;
    let connect = async |field: &str| {
        let (status, page, headers) = visit(&state, form(field)).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        let connection = headers[header::LOCATION].to_str().unwrap();
        get_with(&state, connection, public()).await.1
    };
    let page = connect("&wizard=1").await;
    assert!(page.contains("wiz://"), "{page}");
    let page = connect("&walletconnect=1").await;
    assert!(page.contains("wc:"), "{page}");
    let page = connect("&cashconnect=1").await;
    assert!(page.contains("bch-cc-v1:"), "{page}");
}

#[tokio::test]
async fn an_unknown_wallet_connection_says_so() {
    let node = PublicNode::new(Vec::new()).await;
    let (status, page, _) = get_with(
        &node.state,
        "/dashboard/transaction/wizard/deadbeef",
        public(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains("This wallet connection expired or does not exist."));
    assert!(!page.contains("<script"));
}

#[tokio::test]
async fn a_walletconnect_connection_shows_its_state_without_script() {
    let node = PublicNode::new(Vec::new()).await;
    node.state
        .out_of_band
        .as_ref()
        .unwrap()
        .walletconnect
        .insert_for_test(
            "wcdead".to_string(),
            crate::api::dashboard::out_of_band::connector::JobStatus::Failed {
                reason: "no shares".to_string(),
            },
            PAGE,
        )
        .await;
    let (status, page, headers) = get_with(
        &node.state,
        "/dashboard/transaction/walletconnect/wcdead",
        public(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(page.contains("no shares"));
    assert!(!page.contains("<script"));
}

#[tokio::test]
async fn a_cashconnect_connection_shows_its_state_without_script() {
    let node = PublicNode::new(Vec::new()).await;
    node.state
        .out_of_band
        .as_ref()
        .unwrap()
        .cashconnect
        .insert_for_test(
            "ccdead".to_string(),
            crate::api::dashboard::out_of_band::connector::JobStatus::Waiting {
                wallet: "CashConnect wallet".to_string(),
                note: "sandboxed key".to_string(),
            },
            PAGE,
        )
        .await;
    let (status, page, headers) = get_with(
        &node.state,
        "/dashboard/transaction/cashconnect/ccdead",
        public(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(page.contains("CashConnect wallet"));
    assert!(page.contains("sandboxed key"));
    assert!(page.contains(
        "http-equiv=\"refresh\" content=\"2; url=/dashboard/transaction/cashconnect/ccdead\""
    ));
    assert!(!page.contains("<script"));
}

/// Its user has not accepted the connection yet.
#[tokio::test]
async fn a_wallet_that_has_only_asked_is_not_connected() {
    let node = PublicNode::new(Vec::new()).await;
    let status = crate::api::dashboard::out_of_band::connector::JobStatus::Asked;
    let connector = &node.state.out_of_band.as_ref().unwrap().cashconnect;
    let token = "ccdead".to_string();
    connector.insert_for_test(token, status, PAGE).await;
    let uri = "/dashboard/transaction/cashconnect/ccdead";
    let (_, page, _) = get_with(&node.state, uri, public()).await;
    assert!(page.contains("a link is good for one try"));
    assert!(!page.contains("Connected to"));
}

#[tokio::test]
async fn a_wallet_connection_shows_its_state_without_script() {
    let node = PublicNode::new(Vec::new()).await;
    node.state
        .out_of_band
        .as_ref()
        .unwrap()
        .wizard
        .insert_for_test(
            "deadbeef".to_string(),
            crate::api::dashboard::out_of_band::wizard::JobStatus::Failed {
                reason: "no shares".to_string(),
            },
            PAGE,
        )
        .await;
    let (status, page, headers) = get_with(
        &node.state,
        "/dashboard/transaction/wizard/deadbeef",
        public(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(page.contains("no shares"));
    assert!(!page.contains("<script"));
}

/// As after a pasted signature, not as a connection that failed.
#[tokio::test]
async fn a_transaction_signed_in_a_wallet_waits_for_its_verdict() {
    let node = PublicNode::new(Vec::new()).await;
    let id = payload().id();
    let waits = JobStatus::Told(Outcome::Waits {
        id,
        reason: Some("the tip moved".to_string()),
    });
    let sessions = &node.state.out_of_band.as_ref().unwrap().wizard;
    sessions
        .insert_for_test("deadbeef".to_string(), waits, PAGE)
        .await;
    let (status, page, headers) = get_with(
        &node.state,
        "/dashboard/transaction/wizard/deadbeef",
        public(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(page.contains("It waits for its turn."), "{page}");
    assert!(page.contains(&format!("/dashboard/transaction?id={id}")));
    assert!(!page.contains("ended without a result"));
    assert!(!page.contains("http-equiv=\"refresh\""));
}

/// Nobody's shares count before that, on a node that has just started.
#[tokio::test]
async fn a_signature_waits_until_the_node_has_counted_the_shares() {
    let mut node = PublicNode::new(Vec::new()).await;
    let fields = format!("&signature={SIGNATURE}&until={UNTIL}");
    let (_, page, _) = visit(&node.state, form(&fields)).await;
    assert!(page.contains("It is not checked yet."));
    assert!(page.contains("This node has not counted the shares of the last week yet."));
    // It is there to be sent again.
    assert!(page.contains(r#"<input type="hidden" name="until" value="960995">"#));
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

/// The service takes the payload of [`payload`]'s envelope.
fn take_one(mut requests: UnboundedReceiver<OutOfBandCmd>, news: News) {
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
}

#[tokio::test]
async fn what_an_envelope_names_is_checked_and_announced() {
    let node = PublicNode::with_envelope().await;
    take_one(node.requests, node.news);
    let (status, page, _) = visit(&node.state, form("")).await;
    assert_eq!(status, StatusCode::OK);
    // No other node is connected.
    assert!(page.contains("Only this node has it for now."));
    assert!(page.contains(&address_of(&payload().id().to_string())));
    assert!(!page.contains(TRANSACTION));
}

#[tokio::test]
async fn what_was_announced_is_known_later() {
    let node = PublicNode::with_envelope().await;
    take_one(node.requests, node.news);
    visit(&node.state, form("")).await;
    let page = look(&node.state, &payload().id().to_string()).await;
    assert!(page.contains("Only this node has it for now."));
}

/// The service refuses the payload of [`payload`]'s envelope for another one,
/// which `rival` names.
fn refuse_for_a_rival(mut requests: UnboundedReceiver<OutOfBandCmd>, news: News, rival: &str) {
    let refused = Refused::Held(format!("{rival} is held already"));
    tokio::spawn(async move {
        requests.recv().await.unwrap();
        let settled = Settled {
            id: payload().id(),
            fate: Fate::Refused(refused),
        };
        news.settled.send(settled).unwrap();
    });
}

/// It may be on its way in private.
#[tokio::test]
async fn a_visitor_does_not_read_which_transaction_spends_the_same_coin() {
    let node = PublicNode::with_envelope().await;
    let rival = "77".repeat(32);
    refuse_for_a_rival(node.requests, node.news, &rival);
    let (_, page, _) = visit(&node.state, form("")).await;
    assert!(page.contains("Another transaction here spends the same coin."));
    assert!(!page.contains(&rival));
    let page = look(&node.state, &payload().id().to_string()).await;
    assert!(page.contains("Another transaction here spends the same coin."));
    assert!(!page.contains(&rival));
}

#[tokio::test]
async fn the_operator_reads_which_transaction_spends_the_same_coin() {
    let node = PublicNode::with_envelope().await;
    let rival = "77".repeat(32);
    refuse_for_a_rival(node.requests, node.news, &rival);
    visit(&node.state, form("")).await;
    let login = credentials();
    let headers = [("authorization", login.as_str())];
    let address = address_of(&payload().id().to_string());
    let (_, page, _) = get_with_headers(&node.state, &address, public(), &headers).await;
    assert!(page.contains(&rival));
}

#[tokio::test]
async fn what_is_being_checked_says_so_to_whoever_looks() {
    let mut node = PublicNode::with_envelope().await;
    let state = Arc::clone(&node.state);
    let _visiting = tokio::spawn(async move { visit(&state, form("")).await });
    node.requests.recv().await.unwrap();
    let page = look(&node.state, &payload().id().to_string()).await;
    assert!(page.contains("It waits for its turn."));
    assert!(page.contains("It waits for its check."));
}

#[tokio::test]
async fn a_transaction_nobody_sent_is_not_known() {
    let node = PublicNode::with_envelope().await;
    let page = look(&node.state, &payload().id().to_string()).await;
    assert!(page.contains("This node does not know it."));
}

#[tokio::test]
async fn what_is_no_id_is_not_known() {
    let node = PublicNode::with_envelope().await;
    let page = look(&node.state, "hello").await;
    assert!(page.contains("This node does not know it."));
}

#[tokio::test]
async fn a_node_with_the_service_off_says_so_to_whoever_looks() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let page = look(&state, &payload().id().to_string()).await;
    assert!(page.contains("its out-of-band service is off"));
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
    assert!(page.contains(&address_of(&payload().id().to_string())));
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
