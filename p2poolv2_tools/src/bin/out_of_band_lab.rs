// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Out-of-band regtest lab harness and cost-bar calculator. Run it as
//! `cargo out-of-band-lab <command>` from the repository (an alias in
//! `.cargo/config.toml`).

use p2poolv2_tools::out_of_band_lab::main_entry;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    match main_entry().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("out_of_band_lab: {error}");
            ExitCode::FAILURE
        }
    }
}
