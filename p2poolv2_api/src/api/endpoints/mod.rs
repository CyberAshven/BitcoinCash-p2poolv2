// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod candidates;
pub mod chain_info;
pub mod dag;
pub mod found_blocks;
pub mod hashrate;
pub mod jd_prepare;
pub mod kpi;
pub mod miner;
pub mod miners;
pub mod network;
pub mod out_of_band;
pub mod payout_trees;
pub mod share;
pub mod share_address;
pub mod share_headers;
pub mod share_transaction;
pub mod share_utxos;
pub mod share_version;
pub mod sharechain;
pub mod shares;
pub mod transaction;
pub mod trusted_share;
pub mod unknown_pool_blocks;

/// Maximum number of candidates and shares that can be requested in a single query.
pub(crate) const MAX_NUM_SHARES_IN_RESPONSE: u32 = 100;

/// A query parameter without the blanks around it, or `None` when it is
/// missing or blank, as an empty form field sends it.
pub(crate) fn given(parameter: Option<&str>) -> Option<&str> {
    parameter.map(str::trim).filter(|text| !text.is_empty())
}
