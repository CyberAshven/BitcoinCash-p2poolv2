// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration test for the shares that miners find right before a stop.
//!
//! Runs only with the `sim` feature, which stubs out proof of work.

use crate::common;
use crate::common::sim_node::{SimNode, wait_until};
use std::time::Duration;

/// How long the next start may take to put a stored share on the chain.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

/// Ten shares with one parent wait for the emission worker when the node stops.
/// All of them are in the store after the stop, and one of them grows the chain
/// after the next start.
#[test_log::test(tokio::test)]
async fn shares_found_right_before_a_stop_are_stored() {
    let config = common::default_test_config()
        .with_listen_address("/ip4/127.0.0.1/tcp/6985".to_string())
        .with_max_requests_per_second(100)
        .with_api_port(3085);
    let mut node = SimNode::start(config.clone(), 1).await;
    node.mine_share().await;
    let job = node.prepare_job().await;
    for _ in 0..10 {
        node.emit_share(&job).await;
    }

    node.shutdown().await;
    let stored = node.chain_store_handle.get_blockhashes_for_height(2);
    assert_eq!(stored.len(), 10);

    node.restart(config).await;
    assert!(
        wait_until(CONFIRM_TIMEOUT, || node.confirmed_height() == 2).await,
        "a share from before the stop must grow the chain"
    );
    assert!(stored.contains(&node.confirmed_tip()));
    node.shutdown().await;
}
