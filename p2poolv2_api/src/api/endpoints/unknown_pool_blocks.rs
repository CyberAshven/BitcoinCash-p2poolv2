// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/unknown_pool_blocks`: recent Bitcoin Cash pool blocks whose share this
//! node does not hold, grouped by optional coinbase chain line tag.

use axum::Json;
use p2poolv2_lib::node::unknown_pool_blocks::{UnknownPoolBlockStatus, current};

/// Returns the latest unknown pool block watch snapshot.
pub(crate) async fn unknown_pool_blocks() -> Json<UnknownPoolBlockStatus> {
    Json(current())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2poolv2_lib::node::unknown_pool_blocks::UnknownPoolBlockStage;

    #[tokio::test]
    async fn a_node_without_unknown_pool_blocks_reports_stage_none() {
        let Json(status) = unknown_pool_blocks().await;
        assert_eq!(status.stage, UnknownPoolBlockStage::None);
        assert_eq!(status.message, None);
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["stage"], "none");
        assert!(json["message"].is_null());
    }
}
