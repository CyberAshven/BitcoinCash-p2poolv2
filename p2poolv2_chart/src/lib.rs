// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Blocks chart of the dashboards: who found the blocks of a stretch of
//! time, by the operator each block's coinbase tag claims, drawn as a ring.
//!
//! Two dashboards draw it, the pages the node renders (`p2poolv2_api`) and
//! the WebAssembly app (`p2poolv2_web`). What it counts, its colours and
//! where every part of it goes are decided here, once, with no dependency:
//! [`block_distribution`] counts, [`Donut::new`] lays the count out, and a
//! dashboard writes the result in its own markup.

mod distribution;
mod donut;

pub use distribution::{Distribution, NetworkBlocks, block_distribution};
pub use donut::{CENTRE_X, Donut, HEIGHT, Hole, Label, NEST_NOTE, RingSlice, TextLine, WIDTH};
