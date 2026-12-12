// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A small in-memory Nostr relay for tests (`p2poolv2_tools::nostr_relay`).

use clap::Parser;
use p2poolv2_tools::nostr_relay::{Store, serve};
use std::process::ExitCode;
use std::sync::Arc;

/// A small Nostr relay (NIP-01) for tests: keeps events in memory, the
/// newest per author and `d` tag for addressable kinds, and checks no
/// signature. CI's Nostr end-to-end run points nodes at it as
/// `ws://<listen>`. Not for production.
#[derive(Parser)]
#[command(name = "nostr_relay")]
struct Arguments {
    /// Address to listen on.
    #[arg(short, long, default_value = "127.0.0.1:7777")]
    listen: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let listener = match tokio::net::TcpListener::bind(&arguments.listen).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!(
                "nostr_relay: cannot listen on {}: {error}",
                arguments.listen
            );
            return ExitCode::FAILURE;
        }
    };
    println!("nostr_relay: listening on ws://{}", arguments.listen);
    match serve(listener, Arc::new(Store::default())).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("nostr_relay: {error}");
            ExitCode::FAILURE
        }
    }
}
