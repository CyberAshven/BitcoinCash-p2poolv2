// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod accounting;
pub use p2poolv2_wallet as address;
pub mod auth;
pub mod command;
pub use p2poolv2_config as config;
pub mod address_display;
pub mod logging;
pub mod middleware;
pub mod monitoring_events;
pub mod node;
pub mod out_of_band;
pub mod pool_difficulty;
pub mod service;
pub mod shares;
#[cfg(feature = "sim")]
pub mod sim;
pub mod sim_overrides;
pub mod store;
pub mod stratum;
pub mod utils;

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;

/// This build's version: the crate version and, after a `+`, the commit it
/// was built from (`build.rs`), such as `0.0.1-alpha+0123456789ab`. Peers
/// see it in Identify's agent version, Electrum clients in
/// `server.version`, and the node logs it at start, so two builds of one
/// tag can be told apart.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("P2POOL_GIT_COMMIT"));

pub use service::spawn_peer_service;

#[cfg(test)]
mod version_tests {
    /// The version is the crate version, a `+` and a commit that is not
    /// empty.
    #[test]
    fn the_version_names_the_crate_version_and_the_commit() {
        let commit = super::VERSION
            .strip_prefix(concat!(env!("CARGO_PKG_VERSION"), "+"))
            .expect("the crate version and a plus first");
        assert!(!commit.is_empty());
        assert!(!commit.contains('+'));
    }
}
