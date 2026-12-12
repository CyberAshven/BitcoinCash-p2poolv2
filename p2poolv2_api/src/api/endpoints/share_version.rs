// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `/share_version`: whether the pool is moving to a share version this node
//! does not implement, for a status page or a package's health check.
//!
//! `stage` is `none`, `available`, `expected`, `imminent` or `behind`
//! (`p2poolv2_lib::node::upgrade_watch`); `message` says what to do in plain
//! words, and is `null` at `none`.

use axum::Json;
use p2poolv2_lib::node::upgrade_watch::{UpgradeStatus, current};

/// Returns, for example, `{"stage": "expected", "running_version": 1,
/// "chain_version": 1, "newer_version": 2, "recent_support_percent": 72,
/// "vote_span_support_percent": 14, "newer_share_seen_at": null,
/// "checked_at": 1797000000, "message": "Most of the pool ..."}`.
pub(crate) async fn share_version() -> Json<UpgradeStatus> {
    Json(current())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_node_with_nothing_to_upgrade_reports_stage_none() {
        let Json(status) = share_version().await;
        assert_eq!(
            status.stage,
            p2poolv2_lib::node::upgrade_watch::UpgradeStage::None
        );
        assert_eq!(status.message, None);
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["stage"], "none");
    }
}
