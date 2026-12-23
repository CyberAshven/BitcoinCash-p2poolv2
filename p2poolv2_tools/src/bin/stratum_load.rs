// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Stratum V2 load driver for a regtest node.

use clap::Parser;
use p2poolv2_tools::stratum_load::{LoadOptions, run};
use std::process::ExitCode;
use std::time::Duration;

/// Measure what many Stratum V2 miners cost a node: its processor time and
/// memory, its reply times, and how long a new job takes to reach every
/// miner. For a regtest node on this computer; see docs/tooling.md.
#[derive(Parser)]
#[command(name = "stratum_load")]
struct Arguments {
    /// The node's Stratum V2 address, host:port.
    #[arg(long, default_value = "127.0.0.1:3336")]
    pool: String,
    /// The node's process id.
    #[arg(long)]
    pool_pid: u32,
    /// The node's sv2_authority_public_key. Unset, miners connect in plain
    /// text.
    #[arg(long)]
    authority_public_key: Option<String>,
    /// Miners, of one connection and one channel each.
    #[arg(long, default_value_t = 100)]
    connections: u32,
    /// Miners connecting in a second.
    #[arg(long, default_value_t = 500)]
    connects_per_second: u32,
    /// Submissions a minute from each miner. The node's difficulty
    /// adjustment aims for 18. 0 submits as fast as the node answers.
    #[arg(long, default_value_t = 18.0)]
    submits_per_minute: f64,
    /// Unanswered submissions a miner keeps with --submits-per-minute 0.
    #[arg(long, default_value_t = 64)]
    window: usize,
    /// Seconds between the last connection and the measurement.
    #[arg(long, default_value_t = 5)]
    settle_secs: u64,
    /// Seconds to measure.
    #[arg(long, default_value_t = 30)]
    duration_secs: u64,
}

#[tokio::main]
async fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let authority_public_key = match arguments.authority_public_key.as_deref() {
        Some(text) => match p2poolv2_config::decode_sv2_public_key(text, "authority_public_key") {
            Ok(key) => Some(key),
            Err(error) => {
                eprintln!("stratum_load: {error}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let options = LoadOptions {
        pool: arguments.pool,
        pool_pid: arguments.pool_pid,
        authority_public_key,
        connections: arguments.connections,
        connects_per_second: arguments.connects_per_second,
        submits_per_minute: (arguments.submits_per_minute > 0.0)
            .then_some(arguments.submits_per_minute),
        window: arguments.window.max(1),
        settle: Duration::from_secs(arguments.settle_secs),
        duration: Duration::from_secs(arguments.duration_secs),
    };
    match run(options).await {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("stratum_load: {error}");
            ExitCode::FAILURE
        }
    }
}
