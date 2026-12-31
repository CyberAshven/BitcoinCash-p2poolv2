// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Interactive P2Poolv2 dashboard, written in Rust with Leptos and compiled to
//! WebAssembly. It reads the node's JSON API and `/ws` feed, and looks like
//! the node's own pages: the same markup and the same stylesheets, which
//! trunk bundles from `p2poolv2_api/src/api/dashboard/assets/`. See README.md.

mod api;
mod app;
mod chart;
mod connect;
mod distribution;
mod donut;
mod format;
mod layout;
mod route;
mod views;

use leptos::{logging, mount};
use std::panic;

fn main() {
    panic::set_hook(Box::new(|panic| logging::error!("{panic}")));
    mount::mount_to_body(app::App);
}
