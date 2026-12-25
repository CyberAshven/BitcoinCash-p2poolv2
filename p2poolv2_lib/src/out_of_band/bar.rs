// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The bar: the least fee a payload must pay.
//!
//! A block that reaches the next miner later is more likely to be orphaned,
//! and an orphan costs the whole window. The bar covers that cost:
//!
//! ```text
//! bar = ordinary fee + margin x hops x expected loss per hop
//! delay per hop = round trip + size / bandwidth + check time
//! expected loss per hop = block reward x (1 - e^(-delay / interval))
//! ```
//!
//! The orphan chance `1 - e^(-delay / interval)` is the Faster Blocks
//! CHIP's upper bound. The block reward is the template's coinbase value,
//! subsidy and fees: what the block risks. With one-minute blocks the
//! reward per block is a tenth and the chance per millisecond ten times as
//! high, so the bar in satoshis stays about the same. The lab's numbers are
//! in `docs/out-of-band/lab.md`, "Cost of a slow transaction".

use crate::out_of_band::envelope::EnvelopeSettings;
use std::time::Duration;

/// How a payload reached this node. A payload keeps the route by which this
/// node first saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Route {
    /// Handed to this node by its operator or the "Get a transaction mined" page.
    Local,
    /// Announced by a note signed with a share key that has work in the
    /// last week.
    Note,
    /// Named by an envelope's commit, its bytes handed in after.
    Envelope,
}

/// The settings the bar is worked out from.
#[derive(Debug, Clone, PartialEq)]
pub struct BarSettings {
    /// The ordinary fee, in satoshis per 1,000 bytes: what any transaction
    /// pays to be relayed.
    pub ordinary_fee_per_kb: u64,
    /// One round trip between pool nodes and the miners after them.
    pub round_trip: Duration,
    /// Bits per second a block travels at between two nodes.
    pub bandwidth_bits_per_second: u64,
    /// How many hops a block crosses before most of the network has it.
    pub hops: u32,
    /// How many times the expected loss the bar asks for.
    pub margin: f64,
    /// How much more an envelope's payload must pay than a note's, in
    /// percent of the bar: 100 asks twice the bar.
    pub envelope_surcharge_percent: u32,
}

impl Default for BarSettings {
    /// The lab's settings: 1 sat per byte, 115 ms round trip (0xB10C's
    /// Bitcoin figure, not a BCH measurement), 100 Mbit/s, two hops, a
    /// margin of three, and twice the bar for an envelope.
    fn default() -> Self {
        Self {
            ordinary_fee_per_kb: 1_000,
            round_trip: Duration::from_millis(115),
            bandwidth_bits_per_second: 100_000_000,
            hops: 2,
            margin: 3.0,
            envelope_surcharge_percent: 100,
        }
    }
}

impl BarSettings {
    /// How long a payload of `size` bytes that checks in `check_time` adds
    /// to one hop of a block's spread.
    pub fn delay_per_hop(&self, size: u64, check_time: Duration) -> Duration {
        let bandwidth = self.bandwidth_bits_per_second.max(1) as f64;
        let transfer = Duration::from_secs_f64(size as f64 * 8.0 / bandwidth);
        self.round_trip + transfer + check_time
    }

    /// The bar, in satoshis, for a payload of `size` bytes that checks in
    /// `check_time`, in a block worth `reward` satoshis on a chain whose
    /// blocks come every `interval`, on `route`. Rounded up.
    pub fn bar(
        &self,
        size: u64,
        check_time: Duration,
        reward: u64,
        interval: Duration,
        route: Route,
    ) -> u64 {
        let ordinary = (size as f64 * self.ordinary_fee_per_kb as f64 / 1_000.0).ceil();
        let interval = interval.as_secs_f64().max(f64::MIN_POSITIVE);
        let delay = self.delay_per_hop(size, check_time).as_secs_f64();
        let loss_per_hop = reward as f64 * -(-delay / interval).exp_m1();
        let base = ordinary + self.margin.max(0.0) * f64::from(self.hops) * loss_per_hop;
        let bar = match route {
            Route::Local | Route::Note => base,
            Route::Envelope => base * (1.0 + f64::from(self.envelope_surcharge_percent) / 100.0),
        };
        if bar >= u64::MAX as f64 {
            u64::MAX
        } else {
            bar.ceil() as u64
        }
    }
}

/// What a payload must pay in the next block for the whole pool to take it.
/// Each node sets its own prices and most keep the default ones, so it is the
/// higher of this node's and those.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolBar {
    /// This node's bar.
    pub bar: BarSettings,
    /// What this node asks of envelopes.
    pub envelope: EnvelopeSettings,
    /// What the next block is worth, in satoshis.
    pub reward: u64,
    /// How long it takes on average.
    pub interval: Duration,
}

impl PoolBar {
    /// The least fee, in satoshis, of a payload of `size` bytes that checks in
    /// `check_time`, on `route`.
    pub fn least_fee(&self, size: u64, check_time: Duration, route: Route) -> u64 {
        let bar = |settings: &BarSettings| {
            settings.bar(size, check_time, self.reward, self.interval, route)
        };
        bar(&self.bar).max(bar(&BarSettings::default()))
    }

    /// The least an envelope's commit burns, in satoshis, for a payload of
    /// `size` bytes.
    pub fn least_burn(&self, size: u64) -> u64 {
        let usual = EnvelopeSettings::default().price(size);
        self.envelope.price(size).max(usual)
    }
}

#[cfg(test)]
mod tests;
