// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

#[cfg(all(test, feature = "sim"))]
mod branch_sync_test;
#[cfg(test)]
mod common;
#[cfg(test)]
mod deep_reorg_regtest_test;
#[cfg(test)]
mod dense_height_serving_test;
#[cfg(test)]
mod found_block_rule_regtest_test;
#[cfg(test)]
mod found_block_verifier_regtest_test;
#[cfg(test)]
mod hidden_fork_attack_regtest_test;
#[cfg(test)]
mod hidden_fork_attack_test;
#[cfg(all(test, feature = "sim"))]
mod last_shares_test;
#[cfg(test)]
mod missing_input_test;
#[cfg(test)]
mod node_swarm_test;
#[cfg(test)]
mod organise_pipeline_test;
#[cfg(test)]
mod out_of_band_notes_test;
#[cfg(test)]
mod out_of_band_regtest_test;
#[cfg(test)]
mod payout_tree_regtest_test;
#[cfg(test)]
mod per_share_donation_regtest_test;
#[cfg(test)]
mod pruned_serving_test;
// The sim build shortens the PPLNS window cap to 80 shares, which leaves the
// traded share out of these tests' windows.
#[cfg(all(test, not(feature = "sim")))]
mod share_payout_rights_test;
// The sim build shortens PAYOUT_DEPTH to 100 shares, which leaves the
// 102-share-deep coins these trades spend unspendable.
#[cfg(all(test, not(feature = "sim")))]
mod share_trading_test;
#[cfg(test)]
mod share_transaction_relay_test;
#[cfg(test)]
mod share_version_vote_test;
#[cfg(all(test, feature = "sim"))]
mod stale_share_test;
#[cfg(all(test, feature = "stratum-v1"))]
mod stratum_server_test;
#[cfg(all(test, feature = "sim"))]
mod sync_scenarios_test;
#[cfg(test)]
mod test_api_server_health_check;
#[cfg(test)]
mod unknown_pool_blocks_regtest_test;
#[cfg(test)]
mod weak_anchor_prune_depth_test;
#[cfg(test)]
mod weak_share_pruning_test;
