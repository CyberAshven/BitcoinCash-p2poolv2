// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A miner's login read from a connected wallet, over HTTP: the buttons on the
//! help page, and what the wallet's addresses become there.

use super::out_of_band::{build_state_with_offer, post_to, routes};
use super::*;
use crate::api::dashboard::out_of_band::connector::JobStatus;
use crate::api::dashboard::out_of_band::login::HELP;
use p2poolv2_lib::out_of_band::offer::Offer;
use tokio::net::TcpListener;

/// Press the form's button for `wallet` on the public node with this `state`,
/// with `headers` on top of a browser's.
async fn press(
    state: &Arc<AppState>,
    wallet: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, String, HeaderMap) {
    let path = format!("{HELP}/connect/{wallet}");
    post_to(routes(state, public()), &path, headers, Body::empty()).await
}

#[tokio::test]
async fn the_form_offers_to_ask_a_wallet() {
    let (state, _requests, _news, _folders) =
        build_state_with_offer(None, Offer::default(), None).await;
    let (status, page, _) = get(&state, HELP).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(r#"formaction="/dashboard/help/connect/wizard""#));
    assert!(page.contains(r#"formaction="/dashboard/help/connect/walletconnect""#));
    assert!(!page.contains("<script"));
}

#[tokio::test]
async fn a_node_without_the_service_asks_no_wallet() {
    let (state, _store, _metrics) = build_state(None, Some(BchShareNetwork::Chipnet)).await;
    let (_, page, _) = get(&state, HELP).await;
    assert!(page.contains("name=\"owner\""));
    assert!(!page.contains("formaction"));
    let (status, page, _) = press(&state, "wizard", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("This node connects no wallets"));
}

/// Each button opens the page with the code to scan, which leads back to the
/// form. The node counts no shares yet, and a new miner has none either.
#[tokio::test]
async fn the_buttons_connect_a_wallet() {
    let (mut state, _requests, _news, _folders) =
        build_state_with_offer(None, Offer::default(), None).await;
    let silent_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = silent_proxy.local_addr().unwrap().to_string();
    let service = &mut Arc::get_mut(&mut state).unwrap().out_of_band;
    service.as_mut().unwrap().wallet_relay_proxy = Some(proxy);

    let (status, _, headers) = press(&state, "wizard", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let connection = headers[header::LOCATION].to_str().unwrap();
    assert!(connection.starts_with("/dashboard/transaction/wizard/"));
    let (_, page, _) = get_with(&state, connection, public()).await;
    assert!(page.contains("wiz://"));
    assert!(page.contains(r#"<a href="/dashboard/help">Back to Help</a>"#));

    let (status, _, headers) = press(&state, "walletconnect", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let connection = headers[header::LOCATION].to_str().unwrap();
    assert!(connection.starts_with("/dashboard/transaction/walletconnect/"));
    let (_, page, _) = get_with(&state, connection, public()).await;
    assert!(page.contains("wc:"));
    assert!(page.contains(r#"<a href="/dashboard/help">Back to Help</a>"#));
}

#[tokio::test]
async fn the_form_connects_no_other_wallet() {
    let (state, _requests, _news, _folders) =
        build_state_with_offer(None, Offer::default(), None).await;
    let (status, page, _) = press(&state, "cashconnect", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("WizardConnect and WalletConnect wallets"));
    let (status, _, _) = press(&state, "unheard-of", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A website could use up the connections of a node its visitor runs.
#[tokio::test]
async fn another_site_connects_no_wallet() {
    let (state, _requests, _news, _folders) =
        build_state_with_offer(None, Offer::default(), None).await;
    let from_elsewhere = [("sec-fetch-site", "cross-site")];
    let (status, page, _) = press(&state, "wizard", &from_elsewhere).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(page.contains("not sent from this node's own page"));
}

/// As if they had been typed, so the miner can still change them.
#[tokio::test]
async fn the_wallets_addresses_go_into_the_form() {
    let (state, _requests, _news, _folders) =
        build_state_with_offer(None, Offer::default(), None).await;
    let owner = encode_cashaddr("bchtest", CashAddrType::PayToPublicKeyHash, &[0x22; 20]);
    let payout = encode_cashaddr("bchtest", CashAddrType::PayToPublicKeyHash, &[0x33; 20]);
    let share_address = BchShareAddress::new(BchShareNetwork::Chipnet, [0x22; 20]).encode();
    let shown = JobStatus::Login {
        owner: owner.clone(),
        payout: payout.clone(),
    };
    let sessions = &state.out_of_band.as_ref().unwrap().wizard;
    sessions
        .insert_for_test("deadbeef".to_string(), shown, HELP)
        .await;

    let connection = "/dashboard/transaction/wizard/deadbeef";
    let (status, _, headers) = get_with(&state, connection, public()).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let form = headers[header::LOCATION].to_str().unwrap();
    let (status, page, _) = get_with(&state, form, public()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&format!("value=\"{owner}\"")));
    assert!(page.contains(&format!("value=\"{payout}\"")));
    assert!(page.contains(&format!("User: <code>{payout}</code>")));
    assert!(page.contains(&format!("Password: <code>p2p={share_address}</code>")));
}
