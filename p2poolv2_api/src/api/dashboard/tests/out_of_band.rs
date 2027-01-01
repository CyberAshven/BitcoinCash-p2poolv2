// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! "Get a transaction mined" over HTTP: who may open it, and what becomes of
//! what its form sends. The JSON routes beside it open to the same people.

use super::*;
use crate::api::dashboard::out_of_band::{FORM, PAGE, connector};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::{Message, Secp256k1, SecretKey};
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
use bitcoin::{NetworkKind, PrivateKey};
use futures::stream;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::node::SwarmSend;
use p2poolv2_lib::out_of_band::OutOfBandHandles;
use p2poolv2_lib::out_of_band::bar::{BarSettings, Route};
use p2poolv2_lib::out_of_band::envelope::EnvelopeSettings;
use p2poolv2_lib::out_of_band::note::{Claim, Purpose};
use p2poolv2_lib::out_of_band::notes::NotesNetwork;
use p2poolv2_lib::out_of_band::notes::book::NotesSettings;
use p2poolv2_lib::out_of_band::offer::Offer;
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::service::{
    Accepted, Fate, News, OutOfBandCmd, OutOfBandHandle, OutOfBandStatus, Placed, Quote, Settled,
    Tip,
};
use p2poolv2_lib::out_of_band::voucher;
use p2poolv2_lib::out_of_band::work::WORK_DEPTH;
use p2poolv2_lib::shares::bch_trade::TradeKey;
use p2poolv2_lib::store::found_block::FoundBlock;
use p2poolv2_lib::store::mined_payload::MinedPayload;
use std::io;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// The login of the nodes below.
pub(super) const LOGIN: (&str, &str) = ("operator", "secret-token");

/// The node's id in the pool.
const OWN_PEER: &str = "12D3KooW9tHTtS3inCZiYykw4u5G4frbjVFqhkmJX12gSNCVeH3e";

/// A transaction that spends coins nobody has, in hex.
pub(super) const TRANSACTION: &str = concat!(
    "0200000001",
    "0101010101010101010101010101010101010101010101010101010101010101",
    "0000000000ffffffff01e80300000000000019",
    "51515151515151515151515151515151515151515151515151",
    "00000000",
);

/// A node with the service on, and with a login if `auth` gives one. The
/// service pretends: it holds nothing, and what it is asked for beside its
/// figures comes out of the receiver.
pub(in crate::api::dashboard) async fn build_state_with_service(
    auth: Option<(&str, &str)>,
) -> (
    Arc<AppState>,
    mpsc::UnboundedReceiver<OutOfBandCmd>,
    [tempfile::TempDir; 2],
) {
    let (state, requests, _news, folders) =
        build_state_with_offer(auth, Offer::default(), None).await;
    (state, requests, folders)
}

/// [`build_state_with_service`] on a node whose `key` makes others this
/// `offer`, with what the service tells its news to.
pub(super) async fn build_state_with_offer(
    auth: Option<(&str, &str)>,
    offer: Offer,
    key: Option<TradeKey>,
) -> StateWithNews {
    let node = build_state(auth, Some(BchShareNetwork::Chipnet)).await;
    start_service(node, offer, key)
}

/// [`build_state_with_offer`] once the node has counted the shares of the last
/// week. The relays of the miners' wallets do not answer it, as long as the
/// returned listener lives.
pub(super) async fn build_counted_state(
    auth: Option<(&str, &str)>,
    offer: Offer,
    key: Option<TradeKey>,
) -> (StateWithNews, TcpListener) {
    let node = build_state(auth, Some(BchShareNetwork::Chipnet)).await;
    let now = unix_now() as u32;
    seed_confirmed_test_chain(&node.0.chain_store_handle, WORK_DEPTH + 1, now, 10).await;
    let mut node = start_service(node, offer, key);
    let silent_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = &mut Arc::get_mut(&mut node.0).unwrap().out_of_band;
    let service = service.as_mut().unwrap();
    service.wallet_relay_proxy = Some(silent_proxy.local_addr().unwrap().to_string());
    while !service.notes.status().await.unwrap().work_counted {
        tokio::task::yield_now().await;
    }
    (node, silent_proxy)
}

/// A node, what its service is asked for, what the service tells its news to,
/// and the node's folders.
type StateWithNews = (
    Arc<AppState>,
    mpsc::UnboundedReceiver<OutOfBandCmd>,
    News,
    [tempfile::TempDir; 2],
);

/// Start the service of [`build_state_with_offer`] on a node from
/// [`build_state`].
fn start_service(
    (mut state, store, metrics): (Arc<AppState>, tempfile::TempDir, tempfile::TempDir),
    offer: Offer,
    key: Option<TradeKey>,
) -> StateWithNews {
    let (service, mut commands) = OutOfBandHandle::new();
    let settings = NotesSettings {
        genesis: genesis_for_tests().block_hash(),
        bar: BarSettings::default(),
        envelope: EnvelopeSettings::default(),
        max_payload_bytes: 1_000_000,
        offer,
        network: BitcoinCashNetwork::Chipnet,
    };
    let ceiling = bitcoin::CompactTarget::from_consensus(0x207f_ffff);
    let (notes, news) = NotesNetwork::new(service.clone(), settings, ceiling, key);
    let (swarm, sends) = mpsc::channel::<SwarmSend<()>>(1);
    let chain = state.chain_store_handle.clone();
    tokio::spawn(notes.task.run(swarm, chain, OWN_PEER.parse().unwrap()));
    let handles = OutOfBandHandles {
        max_inputs: 40,
        service,
        notes: notes.handle,
        wallet_relay_proxy: None,
    };
    Arc::get_mut(&mut state).unwrap().out_of_band = Some(handles.into());
    let (asked, requests) = mpsc::unbounded_channel();
    let running = (news.clone(), sends);
    tokio::spawn(async move {
        // The notes run as long as the service and the node do.
        let _running = running;
        while let Some(command) = commands.recv().await {
            match command {
                OutOfBandCmd::Status { reply } => reply.send(OutOfBandStatus::default()).unwrap(),
                other => asked.send(other).unwrap(),
            }
        }
    });
    (state, requests, news, [store, metrics])
}

/// A share key.
pub(super) fn share_key() -> TradeKey {
    let secret = SecretKey::from_slice(&[7; 32]).unwrap();
    TradeKey::new(PrivateKey::new(secret, NetworkKind::Test))
}

/// A body that never comes.
pub(super) fn silence() -> Body {
    Body::from_stream(stream::pending::<Result<Vec<u8>, io::Error>>())
}

/// What the service answers to a check of `payload` with this `fee`.
fn quote_of(payload: &Payload, fee: u64) -> Quote {
    let id = payload.id();
    Quote {
        id,
        txids: vec![id],
        size: payload.size(),
        fee,
        check_ms: 3,
        bar: 90,
        envelope_bar: 180,
        envelope_burn: 85,
    }
}

/// The header that carries [`LOGIN`].
pub(super) fn credentials() -> String {
    let (user, password) = LOGIN;
    let login = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    format!("Basic {login}")
}

/// Send the operator's form with `body` as a browser does, with `headers` on
/// top.
async fn post_form(
    state: &Arc<AppState>,
    web: WebOptions,
    headers: &[(&str, &str)],
    body: String,
) -> (StatusCode, String, HeaderMap) {
    post_to(routes(state, web), FORM, headers, Body::from(body)).await
}

/// The routes of the node with this `state`.
pub(super) fn routes(state: &Arc<AppState>, web: WebOptions) -> Router {
    build_router_with_history(
        Arc::clone(state),
        state.app_config.clone(),
        Arc::new(HashrateHistory::default()),
        web,
    )
}

/// Send a form with `body` to `path` as a browser does, with `headers` on top.
pub(super) async fn post_to(
    app: Router,
    path: &str,
    headers: &[(&str, &str)],
    body: Body,
) -> (StatusCode, String, HeaderMap) {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, "pool.example.org")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app.oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let page = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&page).into_owned(), headers)
}

/// Go where the answer with `headers` to a form leads, as the browser that sent
/// the form: with the cookie that came along.
pub(super) async fn follow(
    state: &Arc<AppState>,
    headers: &HeaderMap,
) -> (StatusCode, String, HeaderMap) {
    let page = headers[header::LOCATION].to_str().unwrap();
    let cookie = headers[header::SET_COOKIE].to_str().unwrap();
    let (cookie, terms) = cookie.split_once("; ").unwrap();
    assert_eq!(
        terms,
        format!("Path={page}; Max-Age=86400; HttpOnly; SameSite=Lax")
    );
    get_with_headers(state, page, public(), &[("cookie", cookie)]).await
}

/// Open the `page` of a wallet connection as the browser that began it.
pub(super) async fn open_own(state: &Arc<AppState>, page: &str) -> (StatusCode, String, HeaderMap) {
    let (_, token) = page.rsplit_once('/').unwrap();
    let cookie = connector::cookie(token);
    get_with_headers(state, page, public(), &[("cookie", &cookie)]).await
}

#[tokio::test]
async fn the_operator_gets_the_form_on_the_page_of_a_public_node() {
    let (state, _requests, _folders) = build_state_with_service(Some(LOGIN)).await;
    let login = [("authorization", credentials())];
    let headers = login
        .each_ref()
        .map(|(name, value)| (*name, value.as_str()));
    let (status, body, _) = get_with_headers(&state, PAGE, public(), &headers).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r##"action="/dashboard/transaction/send#answer""##));
    assert!(body.contains("Waiting for a block"));
}

/// `max_inputs` as the operator set it, not its default.
#[tokio::test]
async fn the_form_says_how_many_inputs_this_node_takes() {
    let (state, _requests, _folders) = build_state_with_service(None).await;
    let (_, form, _) = get(&state, FORM).await;
    assert!(form.contains("up to 40 inputs"));
}

/// A check may take longer than a reader waits, and the service says nothing
/// before it ends.
#[tokio::test]
async fn a_long_check_hides_nothing_of_what_the_notes_say() {
    let (mut state, _requests, _news, _folders) =
        build_state_with_offer(None, Offer::default(), Some(share_key())).await;
    let (busy, _asked) = OutOfBandHandle::new();
    let service = Arc::get_mut(&mut state).unwrap().out_of_band.as_mut();
    service.unwrap().service = busy;
    let (status, page, _) = get(&state, FORM).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("This node is busy with a check"));
    assert!(page.contains("Relayer key"));
}

#[tokio::test]
async fn the_page_of_a_node_with_the_service_off_says_so() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, body, _) = get(&state, PAGE).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("its out-of-band service is off"));
}

#[tokio::test]
async fn a_first_visit_to_the_form_asks_for_the_login() {
    let (state, _requests, _folders) = build_state_with_service(Some(LOGIN)).await;
    let (status, _, headers) = get_with_headers(&state, FORM, public(), &[BROWSER]).await;
    assert!(asks_for_the_login(status, &headers));
}

/// The guide and the overview link to it.
#[tokio::test]
async fn a_first_visit_to_the_page_of_a_private_node_asks_for_the_login() {
    let (state, _requests, _folders) = build_state_with_service(Some(LOGIN)).await;
    let web = WebOptions::default();
    let (status, _, headers) = get_with_headers(&state, PAGE, web, &[BROWSER]).await;
    assert!(asks_for_the_login(status, &headers));
}

#[tokio::test]
async fn a_script_that_opens_the_form_is_not_asked_for_the_login() {
    let (state, _requests, _folders) = build_state_with_service(Some(LOGIN)).await;
    let marked = [("x-requested-with", "p2poolv2_web")];
    let (status, _, headers) = get_with_headers(&state, FORM, public(), &marked).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key(header::WWW_AUTHENTICATE));
}

#[tokio::test]
async fn a_check_answers_with_the_quote_and_keeps_the_text() {
    let (state, mut requests, _folders) = build_state_with_service(None).await;
    let quoting = tokio::spawn(async move {
        let Some(OutOfBandCmd::Quote { payload, reply }) = requests.recv().await else {
            panic!("a check asked the service for something else");
        };
        reply.send(Ok(quote_of(&payload, 7))).unwrap();
        payload.id()
    });
    // A line break in the middle of the hex does no harm.
    let (first, rest) = TRANSACTION.split_at(40);
    let body = format!("transactions={first}%0D%0A{rest}");
    let (status, page, headers) = post_form(&state, WebOptions::default(), &[], body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(page.contains(&quoting.await.unwrap().to_string()));
    assert!(page.contains("It needs at least 83 sats more."));
    assert!(page.contains(rest));
}

#[tokio::test]
async fn what_is_to_stay_here_reaches_the_service_and_leaves_the_box() {
    let (state, mut requests, _folders) = build_state_with_service(None).await;
    tokio::spawn(async move {
        let Some(OutOfBandCmd::Submit {
            payload,
            route: Route::Local,
            claim: None,
            is_for_pool: false,
            reply: Some(reply),
        }) = requests.recv().await
        else {
            panic!("the form asked the service for something else");
        };
        let accepted = Accepted {
            id: payload.id(),
            txids: vec![payload.id()],
            size: payload.size(),
            fee: 90,
            bar: 90,
            pool_bar: 90,
            check_ms: 3,
            placed: Placed::Held,
        };
        reply.send(Ok(accepted)).unwrap();
    });
    let body = format!("transactions={TRANSACTION}&way=local");
    let (status, page, _) = post_form(&state, WebOptions::default(), &[], body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("This node keeps it."));
    assert!(!page.contains(TRANSACTION));
}

#[tokio::test]
async fn what_is_no_transaction_never_reaches_the_service() {
    let (state, mut requests, _folders) = build_state_with_service(None).await;
    let body = "transactions=hello&way=fast".to_string();
    let (status, page, _) = post_form(&state, WebOptions::default(), &[], body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("This is not a transaction to mine."));
    assert!(page.contains(">hello</textarea>"));
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn an_unknown_way_is_refused() {
    let (state, mut requests, _folders) = build_state_with_service(None).await;
    let body = format!("transactions={TRANSACTION}&way=slow");
    let (status, _, _) = post_form(&state, WebOptions::default(), &[], body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn a_public_node_without_a_login_has_no_operator() {
    let (state, mut requests, _folders) = build_state_with_service(None).await;
    let body = format!("transactions={TRANSACTION}&way=local");
    let (status, answer, _) = post_form(&state, public(), &[], body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(answer.contains("This public node has no login"));
    assert!(requests.try_recv().is_err());
}

/// Anyone may send this form there, and it takes up to 16 MB.
#[tokio::test]
async fn a_public_node_without_a_login_does_not_read_the_operators_form() {
    let (state, _requests, _folders) = build_state_with_service(None).await;
    let app = routes(&state, public());
    let (status, _, _) = post_to(app, FORM, &[], silence()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// It is told so before what it sends is read.
#[tokio::test]
async fn nobody_sends_through_the_api_of_a_public_node_without_a_login() {
    let (state, _requests, _folders) = build_state_with_service(None).await;
    let app = routes(&state, public());
    let (status, answer, _) = post_to(app, "/out_of_band", &[], silence()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(answer.contains("This public node has no login"));
}

#[tokio::test]
async fn nobody_has_a_public_node_without_a_login_check_through_the_api() {
    let (state, _requests, _folders) = build_state_with_service(None).await;
    let app = routes(&state, public());
    let (status, _, _) = post_to(app, "/out_of_band/quote", &[], silence()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_public_node_without_a_login_keeps_its_figures_to_itself() {
    let (state, _requests, _folders) = build_state_with_service(None).await;
    let (status, _, _) = get_with(&state, "/out_of_band", public()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_operator_of_a_public_node_reads_its_figures() {
    let (state, _requests, _folders) = build_state_with_service(Some(LOGIN)).await;
    let login = credentials();
    let headers = [("authorization", login.as_str())];
    let (status, answer, _) = get_with_headers(&state, "/out_of_band", public(), &headers).await;
    assert_eq!(status, StatusCode::OK);
    assert!(answer.contains(r#""held":0"#));
}

#[tokio::test]
async fn a_visitor_does_not_read_the_figures_of_a_public_node() {
    let (state, _requests, _folders) = build_state_with_service(Some(LOGIN)).await;
    let (status, _, _) = get_with(&state, "/out_of_band", public()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_node_that_is_not_public_needs_no_login_for_its_figures() {
    let (state, _requests, _folders) = build_state_with_service(None).await;
    let (status, _, _) = get(&state, "/out_of_band").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_form_sent_without_the_login_is_refused() {
    let (state, mut requests, _folders) = build_state_with_service(Some(LOGIN)).await;
    let body = format!("transactions={TRANSACTION}&way=local");
    let (status, _, _) = post_form(&state, public(), &[], body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn a_form_sent_from_another_site_is_refused() {
    let (state, mut requests, _folders) = build_state_with_service(None).await;
    let body = format!("transactions={TRANSACTION}&way=local");
    let headers = [("sec-fetch-site", "cross-site")];
    let (status, page, _) = post_form(&state, WebOptions::default(), &headers, body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(page.contains("not sent from this node's own page"));
    assert!(requests.try_recv().is_err());
}

/// A browser too old for `Sec-Fetch-Site` names the site in `Origin`.
#[tokio::test]
async fn a_form_from_a_foreign_origin_is_refused() {
    let (state, mut requests, _folders) = build_state_with_service(None).await;
    let body = format!("transactions={TRANSACTION}&way=local");
    let headers = [("origin", "https://elsewhere.example.org")];
    let (status, _, _) = post_form(&state, WebOptions::default(), &headers, body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn a_form_from_the_nodes_own_origin_is_taken() {
    let (state, _requests, _folders) = build_state_with_service(None).await;
    let headers = [("origin", "http://pool.example.org")];
    let body = "transactions=hello".to_string();
    let (status, page, _) = post_form(&state, WebOptions::default(), &headers, body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("This is not a transaction to mine."));
}

#[tokio::test]
async fn anyone_reads_what_the_pool_earned_on_a_public_node() {
    let (state, _requests, _folders) = build_state_with_service(Some(LOGIN)).await;
    let mined = MinedPayload {
        id: bitcoin::Txid::all_zeros(),
        fee: 25_000,
        size: 12_345,
        taken_at: 1,
        mined_at: 2,
        block: BlockHash::all_zeros(),
    };
    let block = FoundBlock {
        bitcoin_height: 2,
        bitcoin_blockhash: mined.block,
        share_blockhash: BlockHash::all_zeros(),
        bitcoin_time: 1_700_000_000,
        miner_bitcoin_address: "address".to_string(),
        effort: None,
    };
    let chain = &state.chain_store_handle;
    chain.record_mined_payload(mined).await.unwrap();
    chain.record_accepted_found_block(block).await.unwrap();
    let (status, body, _) = get_with(&state, "/out_of_band/mined", public()).await;
    assert_eq!(status, StatusCode::OK);
    let income: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (&income["payloads"], &income["fees"]),
        (&1.into(), &25_000.into())
    );
    assert_eq!(income["latest"][0]["size"], 12_345);
    let (_, overview, _) = get_with(&state, "/dashboard", public()).await;
    assert!(overview.contains("25,000 sats"));
    assert!(overview.contains(PAGE));
}

#[tokio::test]
async fn a_node_with_the_service_off_has_nothing_mined_to_report() {
    let (state, _store, _metrics) = build_state(None, None).await;
    let (status, _, _) = get(&state, "/out_of_band/mined").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

/// Percent-encode a form value, so a base64 signature survives the POST.
fn form_value(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

#[tokio::test]
async fn the_operator_wallet_connection_waits_for_the_share_count() {
    for field in ["walletconnect=fast", "cashconnect=fast"] {
        let (state, _requests, _folders) = build_state_with_service(None).await;
        let body = format!("transactions={TRANSACTION}&{field}");
        let (status, page, headers) = post_form(&state, WebOptions::default(), &[], body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(page.contains("counting the shares"), "{page}");
        assert!(!headers.contains_key(header::LOCATION));
        let out_of_band = state.out_of_band.as_ref().unwrap();
        let start = if field.starts_with("walletconnect") {
            crate::api::dashboard::out_of_band::walletconnect::start_operator(
                out_of_band,
                TRANSACTION,
                "fast",
                BitcoinCashNetwork::Chipnet,
            )
            .await
        } else {
            crate::api::dashboard::out_of_band::cashconnect::start_operator(
                out_of_band,
                TRANSACTION,
                "fast",
                BitcoinCashNetwork::Chipnet,
            )
            .await
        };
        assert!(start.unwrap_err().contains("counting the shares"));
    }
}

/// A node whose operator can send a transaction, and what has to stay while it
/// runs: its news, its folders and a proxy that never answers.
async fn node_for_an_operator() -> (Arc<AppState>, impl Sized) {
    let ((state, mut requests, news, folders), silent_proxy) =
        build_counted_state(None, Offer::default(), None).await;
    news.tip.send_replace(Some(Tip {
        next_height: 960_005,
        reward: 312_500_000,
        interval: Duration::from_secs(600),
        largest_payload: 31_998_919,
        commits: Vec::new(),
    }));
    let service = state.out_of_band.as_ref().unwrap();
    while service.notes.status().await.unwrap().next_height == 0 {
        tokio::task::yield_now().await;
    }
    tokio::spawn(async move {
        while let Some(OutOfBandCmd::Quote { payload, reply }) = requests.recv().await {
            reply.send(Ok(quote_of(&payload, 1_000))).unwrap();
        }
    });
    (state, (news, folders, silent_proxy))
}

/// Press the operator's button that asks a wallet of this kind. Returns the
/// address of the page for it.
async fn connect(state: &Arc<AppState>, kind: &str) -> String {
    let body = format!("transactions={TRANSACTION}&{kind}=fast");
    let (status, page, headers) = post_form(state, WebOptions::default(), &[], body).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    headers[header::LOCATION].to_str().unwrap().to_string()
}

/// The relay would hand the answer to the first ticket to the connection of the
/// second.
#[tokio::test]
async fn the_operators_wallet_gets_one_request_after_the_other() {
    let (state, _stays) = node_for_an_operator().await;
    let service = state.out_of_band.as_ref().unwrap();
    service.walletconnect.keep_for_test().await;
    let first = connect(&state, "walletconnect").await;
    let second = connect(&state, "walletconnect").await;
    let is_told_to_wait = async {
        while !open_own(&state, &second)
            .await
            .1
            .contains("an earlier request")
        {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), is_told_to_wait)
        .await
        .expect("the second ticket does not wait for the first");
    let (_, page, _) = open_own(&state, &first).await;
    assert!(page.contains("Reading its addresses"), "{page}");
}

/// Everybody at the relay can read the key that a used link named.
#[tokio::test]
async fn every_cashconnect_link_names_a_key_of_its_own() {
    let (state, _stays) = node_for_an_operator().await;
    let key_in_the_link = async || {
        let page = open_own(&state, &connect(&state, "cashconnect").await)
            .await
            .1;
        let (_, link) = page.split_once("bch-cc-v1:")?;
        Some(link[..64].to_string())
    };
    let (first, second) = (key_in_the_link().await, key_in_the_link().await);
    assert!(first.is_some() && second.is_some());
    assert_ne!(first, second);
    let service = state.out_of_band.as_ref().unwrap();
    service.cashconnect.keep_for_test().await;
    assert_eq!(key_in_the_link().await, None, "its wallet is connected");
}

/// The operator's own page signs the ticket in the miner's wallet; the node
/// sends that signature to the pool with no key of its own.
#[tokio::test]
async fn the_operators_wallet_signature_sends_the_ticket_to_the_service() {
    let (state, mut requests, news, _folders) =
        build_state_with_offer(None, Offer::default(), None).await;
    news.tip.send_replace(Some(Tip {
        next_height: 960_005,
        reward: 312_500_000,
        interval: Duration::from_secs(600),
        largest_payload: 31_998_919,
        commits: Vec::new(),
    }));
    let notes = &state.out_of_band.as_ref().unwrap().notes;
    while notes.status().await.unwrap().next_height == 0 {
        tokio::task::yield_now().await;
    }
    let payload = Payload::from_joined(&hex::decode(TRANSACTION).unwrap()).unwrap();
    let id = payload.id();
    let size = payload.size();
    let fee = 1_000;
    let quote = quote_of(&payload, fee);
    let expected = Claim {
        id,
        fee,
        size: size as u32,
        expiry: 960_995,
    };
    let network = BitcoinCashNetwork::Chipnet;
    let line = voucher::ticket_text(network, notes.genesis(), Purpose::Note, &expected);
    let digest = signed_msg_hash(&line);
    let message = Message::from_digest(digest.to_byte_array());
    let secret = SecretKey::from_slice(&[7; 32]).unwrap();
    let signature = Secp256k1::new().sign_ecdsa_recoverable(&message, &secret);
    let signature = BASE64_STANDARD.encode(MessageSignature::new(signature, true).serialize());

    tokio::spawn(async move {
        let Some(OutOfBandCmd::Quote {
            payload: asked,
            reply,
        }) = requests.recv().await
        else {
            panic!("the form asked the service for something else");
        };
        assert_eq!(asked.id(), id);
        reply.send(Ok(quote)).unwrap();
        let Some(OutOfBandCmd::Submit {
            payload: asked,
            route,
            claim,
            is_for_pool,
            reply: None,
        }) = requests.recv().await
        else {
            panic!("the notes did not hand the signed ticket to the service");
        };
        assert_eq!(asked.id(), id);
        assert_eq!(route, Route::Local);
        assert!(is_for_pool);
        assert_eq!(claim, Some(expected));
        news.settled
            .send(Settled {
                id,
                fate: Fate::Accepted(Accepted {
                    id,
                    txids: vec![id],
                    size,
                    fee,
                    bar: 90,
                    pool_bar: 90,
                    check_ms: 3,
                    placed: Placed::Held,
                }),
            })
            .unwrap();
    });
    let body = format!(
        "transactions={TRANSACTION}&way=fast&signature_fast={}",
        form_value(&signature)
    );
    let (status, page, _) = post_form(&state, WebOptions::default(), &[], body).await;
    assert_eq!(status, StatusCode::OK);
    // The node accepted the signed ticket; its own work was not counted, so
    // it says that it keeps the transaction alone.
    assert!(page.contains("Only this node has it."), "{page}");
}
