// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stratum V2 CPU miner for regtest and test networks.

use clap::Parser;
use p2poolv2_tools::sv2_cpu_miner::{MinerOptions, mine};
use std::process::ExitCode;
use std::time::Duration;

/// Stratum V2 CPU miner for regtest and test networks. Opens one standard
/// channel on a P2Pool node's sv2_port, grinds each job's nonce and submits
/// every header that meets the channel target or the network target. It
/// reconnects after the pool goes away. Press Ctrl+C to stop.
///
/// Every option can also come from the environment variable named after it.
#[derive(Parser)]
#[command(name = "sv2_cpu_miner")]
struct Arguments {
    /// The pool's Stratum V2 address, host:port.
    #[arg(long, env = "SV2_MINER_POOL", default_value = "127.0.0.1:3336")]
    pool: String,
    /// The channel's user_identity: <payout address>.<worker>, then the
    /// pool's options, e.g. bchreg:q....cpu,p2p=rp2pool:q...
    #[arg(long, env = "SV2_MINER_USER_IDENTITY")]
    user_identity: String,
    /// The pool's sv2_authority_public_key. Unset, the miner connects in
    /// plain text, which a pool allows only on loopback or a trusted
    /// network.
    #[arg(long, env = "SV2_MINER_AUTHORITY_PUBLIC_KEY")]
    authority_public_key: Option<String>,
    /// Hashing threads.
    #[arg(long, env = "SV2_MINER_THREADS", default_value_t = 1)]
    threads: usize,
    /// Hashes per second announced when the channel opens.
    #[arg(long, env = "SV2_MINER_NOMINAL_HASHRATE", default_value_t = 1.0e6)]
    nominal_hashrate: f32,
    /// Most submissions a minute, 0 for no limit. On regtest nearly every
    /// hash is a block, so this sets how fast the chain grows.
    #[arg(long, env = "SV2_MINER_MAX_SUBMITS_PER_MINUTE", default_value_t = 6)]
    max_submits_per_minute: u32,
    /// Seconds between hashrate lines.
    #[arg(long, env = "SV2_MINER_REPORT_SECS", default_value_t = 30)]
    report_secs: u64,
}

/// Seconds to wait before connecting again.
const RECONNECT_DELAY: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let authority_public_key = match arguments.authority_public_key.as_deref() {
        Some(text) => match p2poolv2_config::decode_sv2_public_key(text, "authority_public_key") {
            Ok(key) => Some(key),
            Err(error) => {
                eprintln!("sv2_cpu_miner: {error}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let options = MinerOptions {
        pool: arguments.pool,
        user_identity: arguments.user_identity,
        authority_public_key,
        threads: arguments.threads,
        nominal_hashrate: arguments.nominal_hashrate,
        max_submits_per_minute: arguments.max_submits_per_minute,
        connect_timeout: Duration::from_secs(10),
        report_interval: Duration::from_secs(arguments.report_secs),
    };
    let mining = async {
        loop {
            if let Err(error) = mine(&options).await {
                eprintln!(
                    "sv2_cpu_miner: {error}; connecting again in {} s",
                    RECONNECT_DELAY.as_secs()
                );
            }
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    };
    tokio::select! {
        _ = mining => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    ExitCode::SUCCESS
}
