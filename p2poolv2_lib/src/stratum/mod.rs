// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node's miner-facing side: jobs out, shares and blocks in.
//!
//! # Miners connect over Stratum V2 only
//!
//! Every node, on every chain and network, takes miners over Stratum V2
//! ([`sv2`]) and nothing else. The config refuses the Stratum V1 settings
//! (`port`, `tls_port`, `tls_cert_path`, `tls_key_path`) and names the one
//! to remove. Why:
//!
//! - Stratum V1 is plain text. Anyone on the path between a miner and the
//!   node can read the login, change the payout address or the share
//!   address it carries, or swap the jobs. Stratum V2 runs the Noise
//!   handshake against the operator's authority key, which the miner pins.
//! - Stratum V1 leaves the block's transactions to the pool. Stratum V2's
//!   Job Declaration lets a miner choose them, which a decentralised pool
//!   exists to allow.
//! - One protocol is one set of limits, timeouts and parsers to keep
//!   correct and to attack.
//!
//! A Stratum V1 device mines through a translator on its own network, such
//! as Pickaxe, which opens Stratum V2 channels to the node; its plain text
//! then never leaves that network.
//!
//! # The Stratum V1 code that is still here
//!
//! The Stratum V1 server inherited from upstream ([`server`]'s `sv1`
//! module, `message_handlers`, `messages`, `tls`, `client_connections` and
//! `session_timeout`) builds only with the `stratum-v1` feature of this
//! crate. No release build, image or package turns it on; the
//! `--all-features` CI jobs build and test it, so it does not rot and an
//! upstream fix there can still be ported. Do not enable it in anything
//! that ships.
//!
//! The rules both protocols share are not Stratum V1 code, so they live
//! outside it and outside [`sv2`], which is the wire protocol:
//! [`pool_share`] turns a submitted header into a block, a share-chain
//! share or a weak share, and [`share_address`] decides whose share
//! address a session mines for.

pub mod block_submit;
#[cfg(feature = "stratum-v1")]
pub mod client_connections;
pub mod difficulty_adjuster;
pub mod emission;
pub mod error;
pub mod merge_disclosure;
#[cfg(feature = "stratum-v1")]
pub mod message_handlers;
#[cfg(feature = "stratum-v1")]
pub mod messages;
pub mod node_p2p_listener;
pub(crate) mod parse_password;
pub mod pool_share;
pub mod server;
pub mod session;
#[cfg(feature = "stratum-v1")]
pub mod session_timeout;
pub(crate) mod share_address;
pub mod sv2;
#[cfg(feature = "stratum-v1")]
pub mod tls;
pub mod util;
pub(crate) mod validate_username;
pub mod work;
pub mod zmq_listener;
