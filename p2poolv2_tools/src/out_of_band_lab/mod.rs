// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Out-of-band regtest lab harness and cost-bar calculator.
//!
//! Ports the experiments documented in `docs/out-of-band/lab.md` into Rust:
//! spawns three throwaway BCHN regtest nodes (`builder <-> relay <-> far`,
//! all with `-acceptnonstdtxn=0` and cookie RPC authentication), runs the
//! real `p2poolv2_lib::out_of_band` service on `builder` with block proposals
//! checked on `relay`, verifies double-spend proof relay to `far`, and
//! prints or writes a structured report.

pub mod cluster;
pub mod cost_bar;
pub mod experiments;
pub mod report;
pub mod tx;

use crate::error::ToolResult;
use clap::{Parser, Subcommand};
use cluster::{ClusterConfig, RegtestCluster, find_bitcoind};
use cost_bar::{CostBarOptions, compute_table, format_table};
use std::path::PathBuf;

/// Command-line interface for `cargo out-of-band-lab`.
#[derive(Debug, Parser)]
#[command(name = "out_of_band_lab")]
pub struct Cli {
    #[command(subcommand)]
    pub command: LabCommand,
}

/// Subcommands supported by `out_of_band_lab`.
#[derive(Debug, Subcommand)]
pub enum LabCommand {
    /// Launch three throwaway BCHN regtest nodes and run all ten out-of-band
    /// experiments against them.
    Run {
        /// Path to BCHN's `bitcoind` binary (falls back to `BITCOIND_BIN`, then `PATH`).
        #[arg(long)]
        bitcoind: Option<PathBuf>,
        /// Optional path to write the JSON report.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Set `-upgrade2027activationtime` one day in the past. Blocks take
        /// one minute only on a BCHN build that has the rule; the report
        /// says which interval the node used.
        #[arg(long)]
        upgrade_2027: bool,
        /// Keep the temporary node data directories after exiting.
        #[arg(long)]
        keep_datadir: bool,
    },
    /// Compute the orphan-cost bar table for ten-minute and one-minute blocks.
    CostBar {
        /// Extra transaction fees per ten-minute block interval, in BCH.
        #[arg(long, default_value_t = 0.0)]
        extra_fees_bch: f64,
        /// Propagation hops before most mining power sees the block.
        #[arg(long, default_value_t = 2)]
        hops: u32,
        /// Multiplier on expected orphan loss.
        #[arg(long, default_value_t = 3.0)]
        margin: f64,
        /// Round-trip latency per hop, in milliseconds.
        #[arg(long, default_value_t = 115)]
        round_trip_ms: u64,
        /// Print JSON instead of an ASCII table.
        #[arg(long)]
        json: bool,
    },
}

/// Parse process arguments and run the chosen subcommand.
pub async fn main_entry() -> ToolResult<()> {
    let cli = Cli::parse();
    let output = run_cli(cli).await?;
    print!("{output}");
    Ok(())
}

/// Execute a parsed CLI command and return the rendered output.
pub async fn run_cli(cli: Cli) -> ToolResult<String> {
    match cli.command {
        LabCommand::Run {
            bitcoind,
            output,
            upgrade_2027,
            keep_datadir,
        } => {
            let binary = find_bitcoind(bitcoind.as_deref())?;
            let config = ClusterConfig {
                bitcoind_bin: binary,
                upgrade_2027,
                keep_datadir,
            };
            let cluster = RegtestCluster::start(&config).await?;
            let lab_report = experiments::run_all(cluster.endpoints(), upgrade_2027).await?;
            if let Some(path) = output {
                lab_report.write_json(&path)?;
            }
            let rendered = lab_report.format_table();
            if !lab_report.all_passed() {
                return Err(crate::error::ToolError::message(format!(
                    "{rendered}\none or more out-of-band lab experiments failed"
                )));
            }
            Ok(rendered)
        }
        LabCommand::CostBar {
            extra_fees_bch,
            hops,
            margin,
            round_trip_ms,
            json,
        } => {
            let options = CostBarOptions {
                extra_fees_bch,
                hops,
                margin,
                round_trip_ms,
            };
            let table = compute_table(&options);
            if json {
                let text = serde_json::to_string_pretty(&table).map_err(|source| {
                    crate::error::ToolError::Json {
                        origin: "cost_bar".to_string(),
                        source,
                    }
                })?;
                Ok(format!("{text}\n"))
            } else {
                Ok(format_table(&table))
            }
        }
    }
}

#[cfg(test)]
mod tests;
