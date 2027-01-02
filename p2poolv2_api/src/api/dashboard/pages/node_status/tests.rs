// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::api::dashboard::pages::tests::site;
use crate::api::node_status::{Finding, NodeWatch};
use crate::api::server::AppConfig;
use axum::http::{HeaderMap, Uri};
use p2poolv2_lib::address::bch_share::BchShareNetwork;

/// A good check is a tile and no more; a check with something to say has a
/// line of its own, louder when it is urgent.
#[test]
fn only_a_check_with_something_to_say_gets_a_line() {
    let app_config = AppConfig {
        network: bitcoin::Network::Testnet4,
        cash_network: Some(BchShareNetwork::Chipnet),
        cors_allowed: false,
    };
    let mut status = NodeWatch::default().status(&app_config, true, None);
    status.checks = vec![
        Check {
            name: "mining",
            label: "Mining",
            finding: Finding {
                level: Level::Good,
                value: "Ready".to_string(),
                detail: "for block 7".to_string(),
                message: None,
                progress: None,
            },
        },
        Check {
            name: "clock",
            label: "Clock",
            finding: Finding {
                level: Level::Notice,
                value: "45 s ahead".to_string(),
                detail: String::new(),
                message: Some("Turn on NTP & wait.".to_string()),
                progress: None,
            },
        },
        Check {
            name: "peers",
            label: "P2Pool peers",
            finding: Finding {
                level: Level::Urgent,
                value: "None".to_string(),
                detail: String::new(),
                message: Some("Check the internet connection.".to_string()),
                progress: None,
            },
        },
    ];

    status.as_of = 1_700_000_001;

    let panel = panel(&status).into_string();

    assert!(panel.contains(" \u{b7} as of 22:13:21 UTC</span></h2>"));
    assert!(panel.contains(
        "<span class=\"status-dot ok\" role=\"img\" aria-label=\"in order\" title=\"in order\">\
         </span>Mining</div><div class=\"v\">Ready</div><div class=\"d\">for block 7</div></div>"
    ));
    assert!(panel.contains(
        "<p class=\"verdict wait\" role=\"status\"><strong>Clock: </strong>Turn on NTP &amp; \
         wait.</p>"
    ));
    assert!(panel.contains(
        "<p class=\"verdict bad\" role=\"alert\"><strong>P2Pool peers: </strong>Check the \
         internet connection.</p>"
    ));
    assert_eq!(panel.matches("class=\"verdict").count(), 2);
    assert_eq!(panel.matches("class=\"status-dot warn\"").count(), 1);
    assert_eq!(panel.matches("class=\"status-dot err\"").count(), 1);
}

#[test]
fn a_sync_draws_a_bar() {
    let app_config = AppConfig {
        network: bitcoin::Network::Testnet4,
        cash_network: Some(BchShareNetwork::Chipnet),
        cors_allowed: false,
    };
    let mut status = NodeWatch::default().status(&app_config, true, None);
    status.checks = vec![Check {
        name: "bitcoin_node",
        label: "BCH node",
        finding: Finding {
            level: Level::Notice,
            value: "Syncing, 29.9%".to_string(),
            detail: "block 465000 of 930000".to_string(),
            message: None,
            progress: Some(0.299_99),
        },
    }];

    let look_again = Reload::in_place(5, &Uri::from_static("/dashboard"), &HeaderMap::new());
    let page = starting(&site(), &status, look_again).into_string();

    assert!(page.contains("<progress max=\"1\" value=\"0.300\" aria-label=\"BCH node\">"));
    assert!(page.contains("<meta http-equiv=\"refresh\" content=\"5; url=/dashboard\">"));
    assert!(page.contains("This page looks again every 5 seconds."));
}
