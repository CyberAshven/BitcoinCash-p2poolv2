// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `cargo asic-split`: one ASIC that mines for many miners
//! (`p2poolv2_tools::asic_split`).

use bitcoin::hex::FromHex;
use clap::{Parser, ValueEnum};
use p2poolv2_tools::asic_split::{MinerGroup, Pool, SplitOptions, run};
use p2poolv2_wallet::bch_share::BchShareNetwork;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

/// Mine with one Stratum V1 ASIC for many miners in turn, each with a
/// connection, a payout address and a share address of its own.
#[derive(Parser)]
#[command(name = "asic_split")]
struct Arguments {
    /// Where the ASIC connects, address:port.
    #[arg(long, default_value = "0.0.0.0:3338")]
    listen: String,
    /// A node's Stratum V2 address, host:port, and after an @ its
    /// sv2_authority_public_key. Without a key the tool connects in plain
    /// text. Give it once for each node; the miners are dealt to the nodes
    /// in turn.
    #[arg(long = "pool", required = true, value_parser = parse_pool)]
    pools: Vec<Pool>,
    /// The miners, as <count>x<part of the hashrate>, such as
    /// 8x3,40x0.7,120x0.2.
    #[arg(long, value_delimiter = ',', required = true)]
    miners: Vec<MinerGroup>,
    /// The network of the miners' addresses.
    #[arg(long, value_enum, default_value_t = SplitNetwork::Chipnet)]
    network: SplitNetwork,
    /// The key hash, 40 hex digits, of a P2PKH address of yours. Miner N is
    /// then paid at the P2SH address of the script <N> OP_DROP OP_DUP
    /// OP_HASH160 <key hash> OP_EQUALVERIFY OP_CHECKSIG, which your key
    /// spends. Without it nobody can spend what the miners are paid.
    #[arg(long, value_parser = parse_key_hash)]
    payout_key_hash: Option<[u8; 20]>,
    /// Hashes a second the ASIC makes with turns of this length, as the
    /// progress lines show it; that is less than on one job.
    #[arg(long, default_value_t = 4.0e12)]
    hashrate: f64,
    /// The difficulty of what the ASIC sends. Set it below that of a weak
    /// share, or weak shares are missed.
    #[arg(long, default_value_t = 32.0)]
    device_difficulty: f64,
    /// Milliseconds the ASIC mines for one miner at a time. An ASIC that
    /// needs a second to start on a new job finds nothing in shorter turns.
    /// In longer ones it loses less, but a small miner's work comes in larger
    /// clumps.
    #[arg(long, default_value_t = 3000)]
    turn_millis: u64,
    /// Write the miners, the turns and what was found here, as JSON lines.
    #[arg(long)]
    log: Option<PathBuf>,
    /// Seconds between progress lines.
    #[arg(long, default_value_t = 60)]
    report_secs: u64,
}

/// The networks whose coins are worth nothing.
#[derive(Clone, Copy, ValueEnum)]
enum SplitNetwork {
    Chipnet,
    Regtest,
}

impl From<SplitNetwork> for BchShareNetwork {
    fn from(network: SplitNetwork) -> Self {
        match network {
            SplitNetwork::Chipnet => BchShareNetwork::Chipnet,
            SplitNetwork::Regtest => BchShareNetwork::Regtest,
        }
    }
}

fn parse_pool(text: &str) -> Result<Pool, String> {
    let (address, key) = match text.split_once('@') {
        Some((address, key)) => (address, Some(key)),
        None => (text, None),
    };
    let authority_public_key = key
        .map(|key| p2poolv2_config::decode_sv2_public_key(key, "the key after the @"))
        .transpose()
        .map_err(|error| error.to_string())?;
    Ok(Pool {
        address: address.to_string(),
        authority_public_key,
    })
}

fn parse_key_hash(text: &str) -> Result<[u8; 20], String> {
    <[u8; 20]>::from_hex(text).map_err(|error| error.to_string())
}

#[tokio::main]
async fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let options = SplitOptions {
        listen: arguments.listen,
        pools: arguments.pools,
        groups: arguments.miners,
        network: arguments.network.into(),
        payout_key_hash: arguments.payout_key_hash,
        hashrate: arguments.hashrate,
        device_difficulty: arguments.device_difficulty,
        turn: Duration::from_millis(arguments.turn_millis.max(1)),
        log: arguments.log,
        report_interval: Duration::from_secs(arguments.report_secs.max(1)),
    };
    tokio::select! {
        ended = run(&options) => match ended {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("asic_split: {error}");
                ExitCode::FAILURE
            }
        },
        _ = tokio::signal::ctrl_c() => ExitCode::SUCCESS,
    }
}
