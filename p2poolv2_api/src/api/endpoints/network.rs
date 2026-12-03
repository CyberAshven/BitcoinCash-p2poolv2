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
/// whether the node asks for a login at all, the two ports are what a
/// frontend such as `p2poolv2_web` prints in the help page's miner
/// connection details, and `sv2_pubkey` is the key it pins.
#[derive(Serialize)]
pub struct NetworkBadge {
    network: String,
    badge: String,
    auth: bool,
    stratum_port: Option<u16>,
    sv2_port: Option<u16>,
    sv2_pubkey: Option<String>,
}

/// Returns `{"network": "Bitcoin Cash chipnet", "badge": "chipnet",
/// "auth": false, "stratum_port": 3333, "sv2_port": 3338, "sv2_pubkey":
/// "9aw8..."}` for a public chipnet node with Noise keys.
pub(crate) async fn network(State(state): State<Arc<AppState>>) -> Json<NetworkBadge> {
    let site = dashboard::site(&state);
    Json(NetworkBadge {
        network: site.network,
        badge: site.badge,
        auth: site.auth,
        stratum_port: site.stratum_port,
        sv2_port: site.sv2_port,
        sv2_pubkey: site.sv2_pubkey,
    })
}
