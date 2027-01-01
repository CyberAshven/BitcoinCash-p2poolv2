// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::api::node_status::{NodeStage, StartStage};
use axum::body::{Body, to_bytes};
use axum::http::Request;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use p2poolv2_lib::address::bch_share::BchShareNetwork;
use p2poolv2_lib::auth::password_to_hmac;
use p2poolv2_lib::node::bitcoin_node_watch::{
    BitcoinNodeFailure, BitcoinNodeReport, BitcoinNodeState, FailureKind,
};
use tokio::sync::watch;
use tower::ServiceExt;

/// A chipnet node whose BCHN is at block 100,000 of 400,000 of its first
/// sync, with the login `operator:secret` when `has_login`.
fn syncing_node(is_public: bool, has_login: bool) -> StartingNode {
    let token = format!("salt${}", password_to_hmac("salt", "secret").unwrap());
    StartingNode {
        login: if has_login {
            ApiLogin::new(Some("operator"), Some(&token))
        } else {
            ApiLogin::new(None, None)
        },
        web: WebOptions {
            public: is_public,
            web_root: None,
        },
        app_config: AppConfig {
            network: bitcoin::Network::Testnet4,
            cash_network: Some(BchShareNetwork::Chipnet),
            cors_allowed: false,
        },
        node_watch: NodeWatch {
            stage: watch::channel(NodeStage::now(StartStage::WaitingForBitcoinNode)).1,
            bitcoin_node: watch::channel(BitcoinNodeState {
                report: Some(BitcoinNodeReport {
                    initial_block_download: Some(true),
                    blocks: Some(100_000),
                    headers: Some(400_000),
                    ..BitcoinNodeReport::default()
                }),
                ..BitcoinNodeState::default()
            })
            .1,
            ..NodeWatch::default()
        },
    }
}

async fn body_text(response: Response) -> String {
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

/// Whatever page is asked for, its address shows how far the start is and
/// loads again, so the page opens there once the node is up.
#[tokio::test]
async fn a_pages_address_shows_how_far_the_start_is() {
    let router = router(syncing_node(false, false));

    let response = router
        .oneshot(
            Request::get("/dashboard/miner?address=bchtest:qq")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[header::RETRY_AFTER], "5");
    assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "DENY");
    let page = body_text(response).await;
    assert!(page.contains("This node is starting"));
    assert!(page.contains("Syncing, 25.0%"));
    assert!(page.contains("block 100000 of 400000"));
    assert!(page.contains(
        "<meta http-equiv=\"refresh\" content=\"5; url=/dashboard/miner?address=bchtest:qq\">"
    ));
}

/// A page names its own address to load it again. One that starts with two
/// slashes is another site to a browser, so it gets no page.
#[tokio::test]
async fn no_page_leads_to_another_site() {
    let router = router(syncing_node(false, false));

    let response = router
        .oneshot(
            Request::get("//example.com/dashboard")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let answer = body_text(response).await;
    assert!(answer.contains("/node_status"));
    assert!(!answer.contains("example.com"));
}

#[tokio::test]
async fn node_status_answers_while_the_other_routes_do_not() {
    let router = router(syncing_node(false, false));

    let status = router
        .clone()
        .oneshot(Request::get("/node_status").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(status.status(), StatusCode::OK);
    let status: serde_json::Value = serde_json::from_str(&body_text(status).await).unwrap();
    assert_eq!(status["stage"], "waiting_for_bitcoin_node");
    assert_eq!(status["bitcoin_node"]["headers"], 400_000);
    assert!(status.get("share_chain").is_none());

    let health = router
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::SERVICE_UNAVAILABLE);

    let blocked = router
        .clone()
        .oneshot(Request::post("/blocked_ips").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(body_text(blocked).await.contains("/node_status"));

    let stylesheet = router
        .oneshot(
            Request::get("/dashboard/assets/dashboard.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stylesheet.status(), StatusCode::OK);
}

/// A client of /ws gives its login in the address, which a starting node does
/// not read: it is told to come back, not that its login is wrong.
#[tokio::test]
async fn a_node_with_a_login_does_not_ask_the_feed_for_it() {
    let router = router(syncing_node(false, true));

    let feed = router
        .oneshot(Request::get("/ws").body(Body::empty()).unwrap())
        .await
        .unwrap();

    assert_eq!(feed.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_node_with_a_login_asks_for_it_from_the_start() {
    let router = router(syncing_node(false, true));

    let response = router
        .clone()
        .oneshot(
            Request::get("/dashboard")
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));

    let unknown = router
        .clone()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);

    let response = router
        .oneshot(
            Request::get("/dashboard")
                .header(
                    header::AUTHORIZATION,
                    format!("Basic {}", STANDARD.encode("operator:secret")),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// Anyone sees that a public node is starting. Why its Bitcoin Cash node
/// does not answer is for the operator, who logs in at `/signin`.
#[tokio::test]
async fn a_public_node_tells_the_reason_to_its_operator_alone() {
    let mut node = syncing_node(true, true);
    node.node_watch.bitcoin_node = watch::channel(BitcoinNodeState {
        failure: Some(BitcoinNodeFailure {
            since: 1_000,
            reason: "connection refused by 10.0.0.7".to_string(),
            kind: FailureKind::Silent,
        }),
        ..BitcoinNodeState::default()
    })
    .1;
    let router = router(node);

    let visitor = router
        .clone()
        .oneshot(Request::get("/dashboard").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(visitor.status(), StatusCode::SERVICE_UNAVAILABLE);
    let page = body_text(visitor).await;
    assert!(page.contains("No answer"));
    assert!(page.contains("href=\"/signin\""));
    assert!(!page.contains("10.0.0.7"));

    let signin = router
        .clone()
        .oneshot(Request::get("/signin").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(signin.status(), StatusCode::UNAUTHORIZED);

    let operator = router
        .oneshot(
            Request::get("/dashboard")
                .header(
                    header::AUTHORIZATION,
                    format!("Basic {}", STANDARD.encode("operator:secret")),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(body_text(operator).await.contains("10.0.0.7"));
}
