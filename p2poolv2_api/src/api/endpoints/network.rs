// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `/network`: the chain this node mines, named as the dashboard names it.
//!
//! A frontend such as `p2poolv2_web` shows it in the same header badge and
//! footer as the server-rendered pages.

use crate::api::dashboard;
use crate::api::server::AppState;
use axum::{Json, extract::State};
use serde::Serialize;
use std::sync::Arc;

/// The network badge as the dashboard names it: `auth` tells a frontend
/// whether the node asks for a login at all, `sv2_port` is what a frontend
/// such as `p2poolv2_web` prints in the help page's miner connection
/// details (miners connect over Stratum V2 only), `sv2_pubkey` is the
/// key it pins, `node_fee_bp` is the fee of this p2pool v2 node in
/// basis points (`0` when no fee address is set; a remote node may set
/// one, and your own node has no fee), and `donation_bp` is the software
/// donation in basis points (`0` when this p2pool v2 node opts out).
/// A frontend shows the two cuts separately and leaves out 0.
#[derive(Serialize)]
pub struct NetworkBadge {
    network: String,
    badge: String,
    auth: bool,
    sv2_port: Option<u16>,
    sv2_pubkey: Option<String>,
    node_fee_bp: u16,
    donation_bp: u16,
}

/// Returns `{"network": "Bitcoin Cash chipnet", "badge": "chipnet",
/// "auth": false, "sv2_port": 3338, "sv2_pubkey":
/// "9aw8...", "node_fee_bp": 100, "donation_bp": 100}` for a public
/// chipnet p2pool v2 node with Noise keys, a fee address set (1%), and
/// the software donation left at its default (1%).
pub(crate) async fn network(State(state): State<Arc<AppState>>) -> Json<NetworkBadge> {
    let site = dashboard::site(&state);
    Json(NetworkBadge {
        network: site.network,
        badge: site.badge,
        auth: site.auth,
        sv2_port: site.sv2_port,
        sv2_pubkey: site.sv2_pubkey,
        node_fee_bp: state.node_fee_bp,
        donation_bp: state.donation_bp,
    })
}
