// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Cost-bar table comparing ten-minute blocks with one-minute blocks.
//!
//! Ports `cost_bar.py` from the reference lab using
//! `p2poolv2_lib::out_of_band::bar::BarSettings` directly so there is only
//! one formula in the repository.

use p2poolv2_lib::out_of_band::bar::{BarSettings, Route};
use serde::Serialize;
use std::fmt::Write as _;
use std::time::Duration;

/// Post-2024 block subsidy on a ten-minute interval (3.125 BCH), in satoshis.
pub const SUBSIDY_10M_SAT: u64 = 312_500_000;

/// Ten-minute block interval in seconds.
pub const INTERVAL_10M_SECS: u64 = 600;

/// One-minute block interval in seconds (2027 upgrade target).
pub const INTERVAL_1M_SECS: u64 = 60;

/// Standard payload profiles from `docs/out-of-band/lab.md`.
pub const STANDARD_PROFILES: [(&str, u64, u64); 5] = [
    ("1 kB format-only", 1_000, 4),
    ("100 kB hash-heavy", 100_000, 13),
    ("100 kB worst-case", 100_000, 370),
    ("1 MB hash-heavy", 1_000_000, 130),
    ("1 MB worst-case", 1_000_000, 3_700),
];

/// Options controlling the cost-bar comparison table.
#[derive(Debug, Clone, PartialEq)]
pub struct CostBarOptions {
    /// Additional fees per ten-minute block interval, in BCH.
    pub extra_fees_bch: f64,
    /// Number of relay hops before most mining power receives the block.
    pub hops: u32,
    /// Margin factor applied to expected orphan loss.
    pub margin: f64,
    /// Round-trip delay per hop, in milliseconds.
    pub round_trip_ms: u64,
}

impl Default for CostBarOptions {
    fn default() -> Self {
        Self {
            extra_fees_bch: 0.0,
            hops: 2,
            margin: 3.0,
            round_trip_ms: 115,
        }
    }
}

/// One row of the cost-bar comparison table.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CostBarRow {
    pub label: String,
    pub size_bytes: u64,
    pub check_ms: u64,
    pub delay_per_hop_ms: f64,
    pub orphan_chance_10m_pct: f64,
    pub orphan_chance_1m_pct: f64,
    pub bar_10m_sat: u64,
    pub bar_1m_sat: u64,
    pub envelope_bar_1m_sat: u64,
    pub linear_overcharge_1m_pct: f64,
}

/// Full comparison table for ten-minute versus one-minute blocks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CostBarTable {
    pub reward_10m_sat: u64,
    pub reward_1m_sat: u64,
    pub sat_per_ms_at_risk: f64,
    pub hops: u32,
    pub margin: f64,
    pub round_trip_ms: u64,
    pub rows: Vec<CostBarRow>,
}

/// Build the cost-bar comparison table for `options`.
pub fn compute_table(options: &CostBarOptions) -> CostBarTable {
    let clamped_extra = if options.extra_fees_bch.is_finite() && options.extra_fees_bch > 0.0 {
        options.extra_fees_bch
    } else {
        0.0
    };
    let extra_sat = (clamped_extra * 100_000_000.0).round() as u64;
    let reward_10m_sat = SUBSIDY_10M_SAT.saturating_add(extra_sat);
    let reward_1m_sat = reward_10m_sat / 10;
    let sat_per_ms_at_risk = reward_10m_sat as f64 / (INTERVAL_10M_SECS as f64 * 1_000.0);

    let settings = BarSettings {
        round_trip: Duration::from_millis(options.round_trip_ms),
        hops: options.hops,
        margin: options.margin,
        ..BarSettings::default()
    };
    let interval_10m = Duration::from_secs(INTERVAL_10M_SECS);
    let interval_1m = Duration::from_secs(INTERVAL_1M_SECS);

    let mut rows = Vec::with_capacity(STANDARD_PROFILES.len());
    for (label, size_bytes, check_ms) in STANDARD_PROFILES {
        let check_time = Duration::from_millis(check_ms);
        let delay = settings.delay_per_hop(size_bytes, check_time);
        let delay_secs = delay.as_secs_f64();
        let chance_10m = -(-delay_secs / INTERVAL_10M_SECS as f64).exp_m1();
        let chance_1m = -(-delay_secs / INTERVAL_1M_SECS as f64).exp_m1();

        let bar_10m_sat = settings.bar(
            size_bytes,
            check_time,
            reward_10m_sat,
            interval_10m,
            Route::Local,
        );
        let bar_1m_sat = settings.bar(
            size_bytes,
            check_time,
            reward_1m_sat,
            interval_1m,
            Route::Local,
        );
        let envelope_bar_1m_sat = settings.bar(
            size_bytes,
            check_time,
            reward_1m_sat,
            interval_1m,
            Route::Envelope,
        );
        let linear_1m = (size_bytes as f64 * settings.ordinary_fee_per_kb as f64 / 1_000.0)
            + settings.margin.max(0.0)
                * f64::from(settings.hops)
                * (reward_1m_sat as f64 * (delay_secs / INTERVAL_1M_SECS as f64));
        let linear_overcharge_1m_pct = if bar_1m_sat > 0 {
            ((linear_1m - bar_1m_sat as f64) / bar_1m_sat as f64) * 100.0
        } else {
            0.0
        };

        rows.push(CostBarRow {
            label: label.to_string(),
            size_bytes,
            check_ms,
            delay_per_hop_ms: delay_secs * 1_000.0,
            orphan_chance_10m_pct: chance_10m * 100.0,
            orphan_chance_1m_pct: chance_1m * 100.0,
            bar_10m_sat,
            bar_1m_sat,
            envelope_bar_1m_sat,
            linear_overcharge_1m_pct,
        });
    }

    CostBarTable {
        reward_10m_sat,
        reward_1m_sat,
        sat_per_ms_at_risk,
        hops: options.hops,
        margin: options.margin,
        round_trip_ms: options.round_trip_ms,
        rows,
    }
}

/// Format a cost-bar table as plain ASCII.
pub fn format_table(table: &CostBarTable) -> String {
    let mut text = String::new();
    let _ = writeln!(
        text,
        "Cost bar: 10-min reward {} sat, 1-min reward {} sat ({:.1} sat/ms at risk, hops={}, margin={}, rtt={} ms)",
        table.reward_10m_sat,
        table.reward_1m_sat,
        table.sat_per_ms_at_risk,
        table.hops,
        table.margin,
        table.round_trip_ms,
    );
    let _ = writeln!(
        text,
        "{:<20} {:>10} {:>9} {:>9} {:>12} {:>12} {:>13} {:>10}",
        "Profile",
        "Delay ms",
        "Orph 10m",
        "Orph 1m",
        "Bar 10m sat",
        "Bar 1m sat",
        "Env 1m sat",
        "Lin +%"
    );
    for row in &table.rows {
        let _ = writeln!(
            text,
            "{:<20} {:>10.1} {:>8.3}% {:>8.3}% {:>12} {:>12} {:>13} {:>9.2}%",
            row.label,
            row.delay_per_hop_ms,
            row.orphan_chance_10m_pct,
            row.orphan_chance_1m_pct,
            row.bar_10m_sat,
            row.bar_1m_sat,
            row.envelope_bar_1m_sat,
            row.linear_overcharge_1m_pct,
        );
    }
    text
}
