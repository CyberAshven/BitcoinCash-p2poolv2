// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A miner's login read from a connected wallet, over HTTP: the buttons of the
//! help page's settings builder, and what the wallet's addresses become there.

use super::out_of_band::{
    build_counted_state, build_state_with_offer, follow, open_own, post_to, routes,
};
use super::*;
use crate::api::dashboard::out_of_band::connector::{self, JobStatus};
use p2poolv2_lib::out_of_band::offer::Offer;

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
    assert!(page.contains("name=\"share_owner\""));
    assert!(!page.contains("formaction"));
    let (status, page, _) = press(&state, "wizard", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("This node connects no wallets"));
}

/// Each button opens the page with a code to scan, which leads back to the
/// form. The wallet that the operator keeps for tickets is not asked.
#[tokio::test]
async fn the_buttons_connect_a_wallet() {
    let ((state, _requests, _news, _folders), _silent_proxy) =
        build_counted_state(None, Offer::default(), None).await;
    let service = state.out_of_band.as_ref().unwrap();
    service.wizard.keep_for_test().await;
    service.walletconnect.keep_for_test().await;

    let (status, _, headers) = press(&state, "wizard", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let connection = headers[header::LOCATION].to_str().unwrap();
    assert!(connection.starts_with("/dashboard/transaction/wizard/"));
    let (_, page, _) = follow(&state, &headers).await;
    assert!(page.contains("wiz://"));
    assert!(page.contains(r#"<a href="/dashboard/help">Back to Help</a>"#));

    let (status, _, headers) = press(&state, "walletconnect", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let connection = headers[header::LOCATION].to_str().unwrap();
    assert!(connection.starts_with("/dashboard/transaction/walletconnect/"));
    let (_, page, _) = follow(&state, &headers).await;
    assert!(page.contains("wc:"));
    assert!(page.contains(r#"<a href="/dashboard/help">Back to Help</a>"#));
}

/// The shares of a miner who comes back would pass for nobody's, and the login
/// would name another owner.
#[tokio::test]
async fn a_login_waits_until_the_shares_are_counted() {
    let (state, _requests, _news, _folders) =
        build_state_with_offer(None, Offer::default(), None).await;
    let (status, page, _) = press(&state, "wizard", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("counting the shares"), "{page}");
    assert!(page.contains("type the two addresses in"), "{page}");
    let (status, page, _) = press(&state, "walletconnect", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("counting the shares"), "{page}");
    assert!(page.contains("type the two addresses in"), "{page}");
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

/// The operator of this node owns the shares of every miner, so there is no
/// owner to ask a wallet for.
#[tokio::test]
async fn a_node_that_owns_the_shares_asks_no_wallet() {
    let (state, _requests, _news, _folders) =
        build_state_with_offer(None, Offer::default(), None).await;
    let owning = pages::Site {
        miner_terms: MinerTerms {
            share_owner: Some("tp2pool:qr7fzmep8g7h7ymfxy74lgc0v950j3r295mz06fluu".to_string()),
            ..MinerTerms::default()
        },
        ..site(&state)
    };
    assert!(owning.connects_wallets);
    let page = pages::help(&owning, "", None).into_string();
    assert!(page.contains("name=\"payout\""));
    assert!(!page.contains("formaction"));
}

/// As if they had been typed, so the miner can still change them. Nobody else
/// gets to see them: whoever connects a wallet of their own could pass the link
/// on, and another miner would find the form filled in with their addresses.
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
    let (status, page, headers) = open_own(&state, connection).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(page.contains(&format!("name=\"share_owner\" value=\"{owner}\"")));
    assert!(page.contains(&format!("name=\"payout\" value=\"{payout}\"")));
    assert!(page.contains(&format!("{payout}.rig1,p2p={share_address}")));
    assert!(!page.contains("http-equiv=\"refresh\""));

    let of_another_connection = connector::cookie("feedbeef");
    let elsewhere = [vec![], vec![("cookie", of_another_connection.as_str())]];
    for cookies in elsewhere {
        let (status, page, headers) =
            get_with_headers(&state, connection, public(), &cookies).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(page.contains("expired or does not exist in this browser"));
        assert!(!page.contains(&owner) && !page.contains(&payout), "{page}");
    }
}
