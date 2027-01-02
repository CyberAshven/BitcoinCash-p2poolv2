// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The settings builder on the Help page. From the miner's device, who builds
//! the block template and the miner's addresses, it prints the settings for
//! that setup (`docs/connecting-a-miner.md`).
//!
//! Pure logic, unit tested natively. Nothing here talks to the node: the
//! addresses a miner types never leave the browser. That is why the share
//! address is converted here, rather than asked of the node. The CashAddr code
//! mirrors `p2poolv2_wallet::bch_share`, which needs the `bitcoin` crate and the
//! C code behind it that the WebAssembly build leaves out. A test checks that
//! the two agree.
//!
//! The share address is only ever converted from the address the miner types
//! as its owner, never filled in from the payout address
//! (`docs/architecture/address-format.md`).

use std::net::Ipv4Addr;

const CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const GENERATOR: [u64; 5] = [
    0x98f2bc8e61,
    0x79b76d99e2,
    0xf33e5fb3c4,
    0xae2eabe2a8,
    0x1e4f43e470,
];
const CHECKSUM_LENGTH: usize = 8;
const P2PKH_VERSION: u8 = 0x00;
const P2SH_VERSION: u8 = 0x08;
const P2SH32_VERSION: u8 = 0x0b;
const TOKEN_AWARE_TYPE: u8 = 0x10;

/// The port Pickaxe serves Stratum V1 devices on in these settings, as its
/// own documentation uses.
const PICKAXE_SV1_PORT: u16 = 3333;
/// The port Pickaxe serves Stratum V2 devices on.
const PICKAXE_SV2_PORT: u16 = 3336;
/// Knuth's Stratum V2 port, its default.
const KNUTH_SV2_PORT: u16 = 8442;

const NODE_PLACEHOLDER: &str = "<this public P2Pool instance>";
const PORT_PLACEHOLDER: &str = "<sv2 port>";
const KEY_PLACEHOLDER: &str = "<SV2 authority pubkey>";
const PAYOUT_PLACEHOLDER: &str = "<payout address>";
const SHARE_PLACEHOLDER: &str = "<share address>";
const PICKAXE_HOST_PLACEHOLDER: &str = "<Pickaxe computer's LAN address>";
const KNUTH_HOST_PLACEHOLDER: &str = "<Knuth computer's LAN address>";

/// The four Bitcoin Cash networks a node can run on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
    Mainnet,
    Chipnet,
    Scalenet,
    Regtest,
}

impl Network {
    /// The network a `/network` badge names, or `None` for any other badge.
    pub fn from_badge(badge: &str) -> Option<Self> {
        match badge {
            "mainnet" => Some(Network::Mainnet),
            "chipnet" => Some(Network::Chipnet),
            "scalenet" => Some(Network::Scalenet),
            "regtest" => Some(Network::Regtest),
            _ => None,
        }
    }

    /// The CashAddr prefix of the network's coin addresses.
    pub fn payout_prefix(self) -> &'static str {
        match self {
            Network::Mainnet => "bitcoincash",
            Network::Chipnet | Network::Scalenet => "bchtest",
            Network::Regtest => "bchreg",
        }
    }

    /// The prefix of the network's share addresses.
    pub fn share_prefix(self) -> &'static str {
        match self {
            Network::Mainnet => "p2pool",
            Network::Chipnet => "tp2pool",
            Network::Scalenet => "sp2pool",
            Network::Regtest => "rp2pool",
        }
    }
}

/// The protocol the mining device speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    Sv2,
    Sv1,
}

/// Who builds the block template the device hashes. Either way the miner
/// mines at this public P2Pool instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Templates {
    /// This public P2Pool instance, for a miner with no node of its own.
    ThisInstance,
    /// The miner's own Stratum V2 node: Knuth.
    Knuth,
    /// The miner's own node without Stratum V2, BCHN or BCHD, read by
    /// Pickaxe.
    OtherNode,
}

/// The Job Declaration mode, when the miner's node builds the template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JdMode {
    /// The transactions go to this public P2Pool instance too, which checks
    /// the block.
    FullTemplate,
    /// Only the coinbase goes to this public P2Pool instance.
    CoinbaseOnly,
}

/// The path the work takes, as `docs/connecting-a-miner.md` describes it.
///
/// Pickaxe, the miner manager and SV2-to-SV1 translator, sits in front of
/// whatever the devices mine at: this public P2Pool instance, or the miner's
/// Knuth. It declares jobs itself only for a node without Stratum V2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// A Stratum V2 device straight to this public P2Pool instance, which
    /// builds the template.
    Direct,
    /// A Stratum V1 device through Pickaxe to this public P2Pool instance,
    /// which builds the template.
    PickaxeToInstance,
    /// A Stratum V2 device straight to the miner's Knuth, which builds the
    /// template and declares it to this public P2Pool instance.
    Knuth,
    /// A device through Pickaxe to the miner's Knuth, which builds the
    /// template and declares it to this public P2Pool instance.
    PickaxeToKnuth,
    /// A device through Pickaxe, which takes the templates from the miner's
    /// BCHN or BCHD and declares them to this public P2Pool instance itself.
    PickaxeDeclares,
}

impl Route {
    /// The path for a device and template source. `via_pickaxe` counts only
    /// where Pickaxe is optional.
    pub fn of(device: Device, templates: Templates, via_pickaxe: bool) -> Self {
        let pickaxe = Self::pickaxe_is_required(device, templates)
            || (via_pickaxe && Self::pickaxe_is_optional(device, templates));
        match (templates, pickaxe) {
            (Templates::ThisInstance, false) => Route::Direct,
            (Templates::ThisInstance, true) => Route::PickaxeToInstance,
            (Templates::Knuth, false) => Route::Knuth,
            (Templates::Knuth, true) => Route::PickaxeToKnuth,
            (Templates::OtherNode, _) => Route::PickaxeDeclares,
        }
    }

    /// A Stratum V1 device needs Pickaxe to translate, and a BCHN or BCHD
    /// speaks no Stratum V2, so Pickaxe reads it and declares the jobs.
    pub fn pickaxe_is_required(device: Device, templates: Templates) -> bool {
        device == Device::Sv1 || templates == Templates::OtherNode
    }

    /// The Help page offers Pickaxe as an option only to a Stratum V2 device
    /// mining on the miner's Knuth. Straight at this public P2Pool instance
    /// the device needs nothing else.
    pub fn pickaxe_is_optional(device: Device, templates: Templates) -> bool {
        device == Device::Sv2 && templates == Templates::Knuth
    }

    /// Whether the devices go through Pickaxe.
    pub fn uses_pickaxe(self) -> bool {
        matches!(
            self,
            Route::PickaxeToInstance | Route::PickaxeToKnuth | Route::PickaxeDeclares
        )
    }
}

/// What the node serving the page says about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Node {
    /// The host the page was loaded from, which miners reach the node at.
    pub host: Option<String>,
    pub sv2_port: Option<u16>,
    pub authority_key: Option<String>,
    pub network: Option<Network>,
}

/// What the miner chose and typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choices {
    pub device: Device,
    pub templates: Templates,
    pub via_pickaxe: bool,
    pub jd_mode: JdMode,
    pub payout: String,
    pub share_owner: String,
    pub worker: String,
    pub pickaxe_host: String,
    pub knuth_host: String,
}

/// One block of settings to copy, under its heading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub title: String,
    pub body: String,
}

/// The settings for the miner's way of connecting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub route: Route,
    /// The path the work takes, such as `SV1 miner → Pickaxe → this public P2Pool instance`.
    pub path: String,
    pub blocks: Vec<Block>,
    pub notes: Vec<String>,
    /// Inputs the builder can't use, each with what to change.
    pub problems: Vec<String>,
    /// The share owner under the share prefix, once a usable one is typed.
    pub share_address: Option<String>,
}

/// Build the settings for `choices` at `node`. Missing or unusable inputs
/// leave their placeholder in the settings and add a problem.
pub fn plan(choices: &Choices, node: &Node) -> Plan {
    let route = Route::of(choices.device, choices.templates, choices.via_pickaxe);
    let mut problems = Vec::new();
    let mut notes = Vec::new();

    let payout = match payout_address(&choices.payout, node.network) {
        Ok(Some(address)) => Some(address),
        Ok(None) => None,
        Err(problem) => {
            problems.push(problem);
            None
        }
    };
    let share = match share_address(&choices.share_owner, node.network) {
        Ok(share) => share,
        Err(problem) => {
            problems.push(problem);
            None
        }
    };
    if choices.share_owner.trim().is_empty() {
        notes.push(
            "Type an address of your own wallet as the share owner. The builder never fills \
             it in from the payout address."
                .to_string(),
        );
    } else if let (Some(payout), Some(share)) = (&payout, &share)
        && same_key(payout, share)
    {
        notes.push(
            "The share owner is your payout address, so one key owns both. A fresh receiving \
             address keeps the two apart, and an exchange's deposit address can never own \
             shares you can sell."
                .to_string(),
        );
    }
    let worker = choices.worker.trim();
    if worker.contains([',', ' ', '\t']) {
        problems.push("A worker name has no commas or spaces.".to_string());
    }

    let identity = format!(
        "{}{}{},p2p={}",
        payout.as_deref().unwrap_or(PAYOUT_PLACEHOLDER),
        if worker.is_empty() { "" } else { "." },
        worker,
        share.as_deref().unwrap_or(SHARE_PLACEHOLDER),
    );
    let device_user = format!(
        "{}{}{}",
        payout.as_deref().unwrap_or(PAYOUT_PLACEHOLDER),
        if worker.is_empty() { "" } else { "." },
        worker,
    );
    let host = node.host.as_deref().unwrap_or(NODE_PLACEHOLDER);
    let port = node
        .sv2_port
        .map_or_else(|| PORT_PLACEHOLDER.to_string(), |port| port.to_string());
    let upstream = format!("{host}:{port}");
    let key = node.authority_key.as_deref().unwrap_or(KEY_PLACEHOLDER);
    let pickaxe_host = given(&choices.pickaxe_host);
    let knuth_host = given(&choices.knuth_host);
    // Knuth's devices name only the worker: its Job Declaration carries the
    // payout and the share address to this public P2Pool instance.
    let knuth_worker = if worker.is_empty() { "rig" } else { worker };
    let miner = match choices.device {
        Device::Sv1 => "SV1 miner",
        Device::Sv2 => "SV2 miner",
    };
    let listen = match choices.device {
        Device::Sv1 => Listen::Sv1(pickaxe_host),
        Device::Sv2 => Listen::Sv2(pickaxe_host),
    };
    // A device behind Pickaxe names only its worker as well: Pickaxe mines
    // under its own --upstream-user.
    let device_at_pickaxe = |user: &str| match choices.device {
        Device::Sv1 => sv1_device_block(pickaxe_host, user),
        Device::Sv2 => sv2_device_block(
            &format!(
                "stratum2+tcp://{}:{PICKAXE_SV2_PORT}/<Pickaxe key>",
                pickaxe_host.unwrap_or(PICKAXE_HOST_PLACEHOLDER)
            ),
            user,
        ),
    };
    let pickaxe_role = match choices.device {
        Device::Sv1 => "Pickaxe translates between your SV1 miner and Stratum V2",
        Device::Sv2 => "Pickaxe manages your SV2 miner",
    };

    // The node's `/network` answer has arrived and names no authority key.
    let keyless = node.network.is_some() && node.authority_key.is_none();

    let (path, blocks) = match route {
        Route::Direct => {
            let url = match &node.authority_key {
                Some(key) => format!("stratum2+tcp://{upstream}/{key}"),
                None => format!("stratum2+tcp://{upstream}"),
            };
            if node.authority_key.is_some() {
                notes.push(
                    "Compare the key with the one this page shows. Pinning it stops anyone \
                     between your miner and this public P2Pool instance from taking the work."
                        .to_string(),
                );
            } else if keyless {
                notes.push(
                    "This public P2Pool instance has no authority key, so its Stratum V2 port is not \
                     encrypted: mine at it only over a network you trust. A Bitaxe always encrypts, \
                     so it cannot connect."
                        .to_string(),
                );
            }
            let key_line = if keyless {
                String::new()
            } else {
                format!("\nKey:  {key}")
            };
            (
                "SV2 miner → this public P2Pool instance".to_string(),
                vec![Block {
                    title: "Your SV2 miner".to_string(),
                    body: format!(
                        "URL:  {url}\nHost: {host}\nPort: {port}{key_line}\nUser: {identity}"
                    ),
                }],
            )
        }
        Route::PickaxeToInstance => {
            notes.push(format!(
                "{pickaxe_role}, and mines at this public P2Pool instance under --upstream-user."
            ));
            if choices.device == Device::Sv2 {
                notes.push(PICKAXE_KEY_NOTE.to_string());
            }
            (
                format!("{miner} → Pickaxe → this public P2Pool instance"),
                vec![
                    pickaxe_block(&listen, &upstream, key, &identity, None),
                    device_at_pickaxe(&device_user),
                ],
            )
        }
        Route::Knuth => {
            notes.push(KNUTH_NOTE.to_string());
            notes.push(jd_mode_note(choices.jd_mode));
            (
                "SV2 miner → your Knuth → this public P2Pool instance (Job Declaration)"
                    .to_string(),
                vec![
                    Block {
                        title: "Knuth's config".to_string(),
                        body: knuth_jd_config(
                            knuth_host.map_or("0.0.0.0", listen_address),
                            payout.as_deref().unwrap_or(PAYOUT_PLACEHOLDER),
                            &upstream,
                            key,
                            &identity,
                            choices.jd_mode,
                        ),
                    },
                    sv2_device_block(
                        &format!(
                            "stratum2+tcp://{}:{KNUTH_SV2_PORT}/<Knuth key>",
                            knuth_host.unwrap_or(KNUTH_HOST_PLACEHOLDER)
                        ),
                        knuth_worker,
                    ),
                ],
            )
        }
        Route::PickaxeToKnuth => {
            // With no address typed, Knuth runs on Pickaxe's computer.
            let knuth = knuth_host.unwrap_or("127.0.0.1");
            notes.push(format!(
                "{pickaxe_role}, and mines at your Knuth. Knuth builds the template and \
                 declares it to this public P2Pool instance."
            ));
            notes.push(KNUTH_NOTE.to_string());
            if choices.device == Device::Sv2 {
                notes.push(PICKAXE_KEY_NOTE.to_string());
            }
            notes.push(jd_mode_note(choices.jd_mode));
            (
                format!(
                    "{miner} → Pickaxe → your Knuth → this public P2Pool instance (Job Declaration)"
                ),
                vec![
                    Block {
                        title: "Knuth's config".to_string(),
                        body: knuth_jd_config(
                            knuth_host.map_or("127.0.0.1", listen_address),
                            payout.as_deref().unwrap_or(PAYOUT_PLACEHOLDER),
                            &upstream,
                            key,
                            &identity,
                            choices.jd_mode,
                        ),
                    },
                    pickaxe_block(
                        &listen,
                        &format!("{knuth}:{KNUTH_SV2_PORT}"),
                        "<Knuth key>",
                        knuth_worker,
                        None,
                    ),
                    device_at_pickaxe(knuth_worker),
                ],
            )
        }
        Route::PickaxeDeclares => {
            notes.push(format!(
                "{pickaxe_role}. Your BCHN or BCHD speaks no Stratum V2, so Pickaxe takes its \
                 templates and declares them to this public P2Pool instance itself."
            ));
            notes.push(
                "Save your BCHN or BCHD in Pickaxe's setup first (run pickaxe), as for solo \
                 mining. It finds a BCHN on the same computer by its cookie."
                    .to_string(),
            );
            if choices.device == Device::Sv2 {
                notes.push(PICKAXE_KEY_NOTE.to_string());
            }
            notes.push(jd_mode_note(choices.jd_mode));
            (
                format!(
                    "{miner} → Pickaxe, with templates from your own node → this public P2Pool instance \
                     (Job Declaration)"
                ),
                vec![
                    pickaxe_block(&listen, &upstream, key, &identity, Some(choices.jd_mode)),
                    device_at_pickaxe(&device_user),
                ],
            )
        }
    };
    // Pickaxe needs the instance's key to start, and Knuth's Job Declaration
    // always connects over Noise, so neither reaches an instance without one.
    if keyless && route != Route::Direct {
        let client = match route {
            Route::Knuth | Route::PickaxeToKnuth => "Knuth's Job Declaration",
            _ => "Pickaxe",
        };
        let other_way = if choices.device == Device::Sv2 {
            " An SV2 device that needs no encryption can still mine at it straight, with no node \
             of your own."
        } else {
            ""
        };
        problems.push(format!(
            "This public P2Pool instance has no Stratum V2 authority key, and {client} connects only \
             to an instance that has one: ask its operator to set one.{other_way}"
        ));
    }
    if node.network.is_none() {
        problems.push(
            "This page doesn't know the network of this public P2Pool instance yet.".to_string(),
        );
    }
    Plan {
        route,
        path,
        blocks,
        notes,
        problems,
        share_address: share,
    }
}

/// Where Pickaxe listens for the devices, and on which computer address.
enum Listen<'a> {
    Sv1(Option<&'a str>),
    Sv2(Option<&'a str>),
}

/// Where a program listens on the computer `host`: at that address, or at every
/// one when `host` is a name, as Pickaxe and Knuth can listen at no name.
fn listen_address(host: &str) -> &str {
    if host.parse::<Ipv4Addr>().is_ok() {
        host
    } else {
        "0.0.0.0"
    }
}

/// The `pickaxe stratum-v2 serve` command on one line, so it pastes the same
/// in every shell. The upstream is this public P2Pool instance or the miner's
/// Knuth; `jd` makes Pickaxe declare the jobs itself, in that mode.
fn pickaxe_block(
    listen: &Listen<'_>,
    upstream: &str,
    key: &str,
    user: &str,
    jd: Option<JdMode>,
) -> Block {
    let listen = match listen {
        Listen::Sv1(host) => format!(
            "--sv1-listen {}:{PICKAXE_SV1_PORT}",
            host.map_or("0.0.0.0", listen_address)
        ),
        Listen::Sv2(host) => format!(
            "--listen {}:{PICKAXE_SV2_PORT}",
            host.map_or("0.0.0.0", listen_address)
        ),
    };
    let mut command = format!(
        "pickaxe stratum-v2 serve {listen} --upstream {upstream} --upstream-key {key} \
         --upstream-user {user}"
    );
    match jd {
        Some(JdMode::FullTemplate) => command.push_str(" --job-declaration full"),
        Some(JdMode::CoinbaseOnly) => command.push_str(" --job-declaration coinbase"),
        None => {}
    }
    Block {
        title: "Pickaxe".to_string(),
        body: command,
    }
}

fn sv2_device_block(url: &str, user: &str) -> Block {
    Block {
        title: "Your SV2 miner".to_string(),
        body: format!("URL:  {url}\nUser: {user}"),
    }
}

fn sv1_device_block(pickaxe_host: Option<&str>, user: &str) -> Block {
    Block {
        title: "Your SV1 miner".to_string(),
        body: format!(
            "URL:      stratum+tcp://{}:{PICKAXE_SV1_PORT}\nUser:     {user}\nPassword: x",
            pickaxe_host.unwrap_or(PICKAXE_HOST_PLACEHOLDER)
        ),
    }
}

/// Knuth's settings: its Mining Protocol server, listening on `bind` for
/// the devices or Pickaxe, and its Job Declaration client, whose two
/// connections both go to this public P2Pool instance's one Stratum V2 port.
fn knuth_jd_config(
    bind: &str,
    payout: &str,
    upstream: &str,
    key: &str,
    identity: &str,
    mode: JdMode,
) -> String {
    let mode = match mode {
        JdMode::FullTemplate => "full-template",
        JdMode::CoinbaseOnly => "coinbase-only",
    };
    format!(
        "sv2.enabled                        = true\n\
         sv2.bind                           = {bind}\n\
         sv2.port                           = {KNUTH_SV2_PORT}\n\
         sv2.noise                          = true\n\
         sv2.mining.enabled                 = true\n\
         sv2.mining.address                 = {payout}\n\
         sv2.jd.enabled                     = true\n\
         sv2.jd.mining_address              = {upstream}\n\
         sv2.jd.mining_authority_public_key = {key}\n\
         sv2.jd.jds_address                 = {upstream}\n\
         sv2.jd.jds_authority_public_key    = {key}\n\
         sv2.jd.user_identity               = {identity}\n\
         sv2.jd.mode                        = {mode}"
    )
}

const KNUTH_NOTE: &str = "Knuth can serve miners only in a version after v1.11.0. It prints its \
                          own authority key when it starts. sv2.mining.address is where blocks pay \
                          while this public P2Pool instance can't be reached.";

const PICKAXE_KEY_NOTE: &str =
    "Pickaxe's own key is on its dashboard: press i for Connection info.";

fn jd_mode_note(mode: JdMode) -> String {
    match mode {
        JdMode::FullTemplate => "Full-Template: your own node sends its transactions too, and \
                                 this public P2Pool instance checks the whole block."
            .to_string(),
        JdMode::CoinbaseOnly => "Coinbase-Only: your transactions stay on your own node, which \
                                 broadcasts the blocks it finds. A share that found a block is \
                                 paid once that block is on the chain."
            .to_string(),
    }
}

/// The trimmed text, or `None` when nothing was typed.
fn given(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Whether a payout CashAddr and a share address name the same key.
fn same_key(payout: &str, share: &str) -> bool {
    match (decode(payout, ""), decode(share, "")) {
        (Ok(payout), Ok(share)) => payout.hash == share.hash,
        _ => false,
    }
}

/// A decoded CashAddr: its prefix, version byte and hash.
#[derive(Debug, PartialEq, Eq)]
struct CashAddr {
    prefix: String,
    version: u8,
    hash: Vec<u8>,
}

/// The payout CashAddr in its canonical form, `None` when nothing was typed.
/// Any type P2Pool pays: P2PKH, P2SH and P2SH32, plain or token-aware.
pub fn payout_address(input: &str, network: Option<Network>) -> Result<Option<String>, String> {
    let Some(input) = given(input) else {
        return Ok(None);
    };
    let Some(network) = network else {
        return Ok(None);
    };
    let decoded = decode(input, network.payout_prefix())
        .map_err(|problem| format!("The payout address doesn't read as a CashAddr: {problem}."))?;
    if decoded.prefix == network.share_prefix() {
        return Err(format!(
            "That is a share address. The payout address is a regular {}: address.",
            network.payout_prefix()
        ));
    }
    if decoded.prefix != network.payout_prefix() {
        return Err(format!(
            "The payout address is for another network: this public P2Pool instance pays {}: addresses.",
            network.payout_prefix()
        ));
    }
    match (decoded.version & !TOKEN_AWARE_TYPE, decoded.hash.len()) {
        (P2PKH_VERSION | P2SH_VERSION, 20) | (P2SH32_VERSION, 32) => Ok(Some(encode(
            &decoded.prefix,
            decoded.version,
            &decoded.hash,
        ))),
        _ => Err("The payout address has a type P2Pool doesn't pay.".to_string()),
    }
}

/// The share address for the owner the miner typed, `None` when nothing was
/// typed. A P2PKH CashAddr of the miner's wallet (`q…`, or its token-aware
/// `z…`) keeps its key hash under the share prefix, as
/// `p2poolv2_cli bch-share-address` does; a share address is taken as it is.
pub fn share_address(input: &str, network: Option<Network>) -> Result<Option<String>, String> {
    let Some(input) = given(input) else {
        return Ok(None);
    };
    let Some(network) = network else {
        return Ok(None);
    };
    let decoded = decode(input, network.payout_prefix())
        .map_err(|problem| format!("The share owner doesn't read as a CashAddr: {problem}."))?;
    if decoded.prefix != network.payout_prefix() && decoded.prefix != network.share_prefix() {
        return Err(format!(
            "The share owner is for another network: on this public P2Pool instance it is a {}: or {}: address.",
            network.payout_prefix(),
            network.share_prefix()
        ));
    }
    if decoded.version & !TOKEN_AWARE_TYPE != P2PKH_VERSION || decoded.hash.len() != 20 {
        return Err(
            "Only a P2PKH address (q… or z…) can own shares. Ask your wallet for a regular \
             receiving address."
                .to_string(),
        );
    }
    if decoded.prefix == network.share_prefix() && decoded.version != P2PKH_VERSION {
        return Err("A share address is a plain P2PKH (q…).".to_string());
    }
    Ok(Some(encode(
        network.share_prefix(),
        P2PKH_VERSION,
        &decoded.hash,
    )))
}

/// Decode a CashAddr. With no `prefix:` part, `default_prefix` is assumed,
/// as wallets often show the address without it.
fn decode(address: &str, default_prefix: &str) -> Result<CashAddr, &'static str> {
    let address = address.trim();
    let lowered = if !address
        .chars()
        .any(|character| character.is_ascii_uppercase())
    {
        address.to_string()
    } else if !address
        .chars()
        .any(|character| character.is_ascii_lowercase())
    {
        address.to_ascii_lowercase()
    } else {
        return Err("it mixes uppercase and lowercase");
    };
    let (prefix, payload) = match lowered.rsplit_once(':') {
        Some((prefix, payload)) => (prefix.to_string(), payload.to_string()),
        None => (default_prefix.to_string(), lowered),
    };
    if prefix.is_empty() || payload.len() <= CHECKSUM_LENGTH {
        return Err("it is too short");
    }
    let values = payload
        .bytes()
        .map(|character| {
            CHARSET
                .iter()
                .position(|&valid| valid == character)
                .map(|position| position as u8)
        })
        .collect::<Option<Vec<u8>>>()
        .ok_or("it has a character CashAddr doesn't use")?;
    let mut checked = prefix_expand(&prefix);
    checked.extend_from_slice(&values);
    if polymod(&checked) != 1 {
        return Err("its checksum is wrong, so a character is mistyped");
    }
    let data = &values[..values.len() - CHECKSUM_LENGTH];
    let bytes = convert_bits(data, 5, 8, false).ok_or("its payload is malformed")?;
    let (&version, hash) = bytes.split_first().ok_or("it is empty")?;
    Ok(CashAddr {
        prefix,
        version,
        hash: hash.to_vec(),
    })
}

fn encode(prefix: &str, version: u8, hash: &[u8]) -> String {
    let mut payload = Vec::with_capacity(1 + hash.len());
    payload.push(version);
    payload.extend_from_slice(hash);
    let values = convert_bits(&payload, 8, 5, true).unwrap_or_default();
    let mut checked = prefix_expand(prefix);
    checked.extend_from_slice(&values);
    checked.extend_from_slice(&[0; CHECKSUM_LENGTH]);
    let checksum = polymod(&checked) ^ 1;
    let mut address = String::with_capacity(prefix.len() + 1 + values.len() + CHECKSUM_LENGTH);
    address.push_str(prefix);
    address.push(':');
    for value in &values {
        address.push(CHARSET[usize::from(*value)] as char);
    }
    for index in 0..CHECKSUM_LENGTH {
        address.push(CHARSET[((checksum >> (5 * (7 - index))) & 0x1f) as usize] as char);
    }
    address
}

fn prefix_expand(prefix: &str) -> Vec<u8> {
    let mut expanded: Vec<u8> = prefix.bytes().map(|byte| byte & 0x1f).collect();
    expanded.push(0);
    expanded
}

fn polymod(values: &[u8]) -> u64 {
    let mut checksum = 1u64;
    for value in values {
        let top = checksum >> 35;
        checksum = ((checksum & 0x07_ffff_ffff) << 5) ^ u64::from(*value);
        for (index, generator) in GENERATOR.iter().enumerate() {
            if (top >> index) & 1 == 1 {
                checksum ^= generator;
            }
        }
    }
    checksum
}

/// Regroup bits, as CashAddr packs 8-bit bytes into 5-bit characters. Without
/// `pad`, leftover bits must be zero padding, or the input is refused.
fn convert_bits(data: &[u8], from: u32, to: u32, pad: bool) -> Option<Vec<u8>> {
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    let max = (1u32 << to) - 1;
    let mut converted = Vec::with_capacity(data.len() * from as usize / to as usize + 1);
    for value in data {
        let value = u32::from(*value);
        if value >> from != 0 {
            return None;
        }
        accumulator = (accumulator << from) | value;
        bits += from;
        while bits >= to {
            bits -= to;
            converted.push(((accumulator >> bits) & max) as u8);
        }
    }
    if pad {
        if bits > 0 {
            converted.push(((accumulator << (to - bits)) & max) as u8);
        }
    } else if bits >= from || ((accumulator << (to - bits)) & max) != 0 {
        return None;
    }
    Some(converted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices(device: Device, templates: Templates) -> Choices {
        Choices {
            device,
            templates,
            via_pickaxe: false,
            jd_mode: JdMode::CoinbaseOnly,
            payout: String::new(),
            share_owner: String::new(),
            worker: "rig1".to_string(),
            pickaxe_host: String::new(),
            knuth_host: String::new(),
        }
    }

    fn chipnet_node() -> Node {
        Node {
            host: Some("pool.example".to_string()),
            sv2_port: Some(3338),
            authority_key: Some("9aw8key".to_string()),
            network: Some(Network::Chipnet),
        }
    }

    fn text(plan: &Plan) -> String {
        plan.blocks
            .iter()
            .map(|block| block.body.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    // The CLI's own vectors (p2poolv2_cli bch_share_address tests).
    #[test]
    fn test_a_p2pkh_keeps_its_hash_under_the_share_prefix() {
        assert_eq!(
            share_address(
                "bchreg:qrr4pe4ret3zwmj0428rtksq83ql80w6myqjlk828q",
                Some(Network::Regtest)
            ),
            Ok(Some(
                "rp2pool:qrr4pe4ret3zwmj0428rtksq83ql80w6my7w2wp75h".to_string()
            ))
        );
    }

    #[test]
    fn test_a_token_aware_p2pkh_gives_the_same_share_address_as_its_plain_form() {
        let plain = share_address(
            "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr",
            Some(Network::Chipnet),
        );
        let token_aware = share_address(
            "bchtest:zr7fzmep8g7h7ymfxy74lgc0v950j3r295x8qj2hgs",
            Some(Network::Chipnet),
        );
        assert!(matches!(&plain, Ok(Some(address)) if address.starts_with("tp2pool:q")));
        assert_eq!(plain, token_aware);
    }

    #[test]
    fn test_an_address_without_its_prefix_takes_the_network_prefix() {
        assert_eq!(
            share_address(
                "qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr",
                Some(Network::Chipnet)
            ),
            share_address(
                "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr",
                Some(Network::Chipnet)
            ),
        );
    }

    #[test]
    fn test_a_share_address_is_taken_as_it_is() {
        let share = share_address(
            "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr",
            Some(Network::Chipnet),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            share_address(&share, Some(Network::Chipnet)),
            Ok(Some(share.clone()))
        );
        assert_eq!(
            share_address(&share.to_ascii_uppercase(), Some(Network::Chipnet)),
            Ok(Some(share))
        );
    }

    #[test]
    fn test_a_p2sh_cannot_own_shares() {
        let problem = share_address(
            "bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t",
            Some(Network::Chipnet),
        )
        .unwrap_err();
        assert!(problem.contains("Only a P2PKH"), "{problem}");
    }

    #[test]
    fn test_a_mistyped_character_fails_the_checksum() {
        let problem = share_address(
            "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hq",
            Some(Network::Chipnet),
        )
        .unwrap_err();
        assert!(problem.contains("checksum"), "{problem}");
    }

    #[test]
    fn test_an_address_of_another_network_is_refused() {
        assert!(
            share_address(
                "bitcoincash:qr6m7j9njldwwzlg9v7v53unlr4jkmx6eylep8ekg2",
                Some(Network::Chipnet)
            )
            .is_err()
        );
        assert!(
            payout_address(
                "bitcoincash:qr6m7j9njldwwzlg9v7v53unlr4jkmx6eylep8ekg2",
                Some(Network::Chipnet)
            )
            .is_err()
        );
    }

    #[test]
    fn test_a_payout_may_be_p2sh_but_not_a_share_address() {
        assert!(
            payout_address(
                "bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t",
                Some(Network::Chipnet)
            )
            .is_ok_and(|address| address.is_some())
        );
        let share = share_address(
            "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr",
            Some(Network::Chipnet),
        )
        .unwrap()
        .unwrap();
        assert!(payout_address(&share, Some(Network::Chipnet)).is_err());
    }

    #[test]
    // An SV2 device goes straight to this public P2Pool instance, or to its
    // Knuth with Pickaxe optional, or through Pickaxe with BCHN or BCHD. An
    // SV1 device goes through Pickaxe in every case.
    fn test_every_device_and_template_source_has_its_way() {
        use Device::*;
        use Templates::*;
        assert_eq!(Route::of(Sv2, ThisInstance, false), Route::Direct);
        assert_eq!(Route::of(Sv2, ThisInstance, true), Route::Direct);
        assert_eq!(
            Route::of(Sv1, ThisInstance, false),
            Route::PickaxeToInstance
        );
        assert_eq!(Route::of(Sv1, ThisInstance, true), Route::PickaxeToInstance);
        assert_eq!(Route::of(Sv2, Knuth, false), Route::Knuth);
        assert_eq!(Route::of(Sv2, Knuth, true), Route::PickaxeToKnuth);
        assert_eq!(Route::of(Sv1, Knuth, false), Route::PickaxeToKnuth);
        assert_eq!(Route::of(Sv2, OtherNode, false), Route::PickaxeDeclares);
        assert_eq!(Route::of(Sv1, OtherNode, false), Route::PickaxeDeclares);
        assert_eq!(Route::of(Sv1, OtherNode, true), Route::PickaxeDeclares);
        assert!(Route::pickaxe_is_optional(Sv2, Knuth));
        assert!(!Route::pickaxe_is_optional(Sv2, ThisInstance));
        assert!(!Route::pickaxe_is_optional(Sv1, ThisInstance));
        assert!(!Route::pickaxe_is_optional(Sv1, Knuth));
        assert!(Route::pickaxe_is_required(Sv2, OtherNode));
    }

    // An SV2 device with Knuth may still go through Pickaxe, as its manager.
    // Pickaxe then mines at Knuth, and Knuth still declares the jobs.
    #[test]
    fn test_an_sv2_miner_with_knuth_may_go_through_pickaxe_to_knuth() {
        let mut choices = choices(Device::Sv2, Templates::Knuth);
        choices.via_pickaxe = true;
        let plan = plan(&choices, &chipnet_node());
        assert_eq!(plan.route, Route::PickaxeToKnuth);
        assert_eq!(
            plan.path,
            "SV2 miner → Pickaxe → your Knuth → this public P2Pool instance (Job Declaration)"
        );
        let text = text(&plan);
        assert!(text.contains(
            "pickaxe stratum-v2 serve --listen 0.0.0.0:3336 --upstream 127.0.0.1:8442 \
             --upstream-key <Knuth key> --upstream-user rig1"
        ));
        assert!(text.contains("sv2.jd.jds_address                 = pool.example:3338"));
        assert!(
            text.contains(
                "URL:  stratum2+tcp://<Pickaxe computer's LAN address>:3336/<Pickaxe key>"
            )
        );
        assert!(!text.contains("--job-declaration"));
    }

    #[test]
    fn test_the_share_address_is_never_filled_in_from_the_payout() {
        let mut choices = choices(Device::Sv2, Templates::ThisInstance);
        choices.payout = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr".to_string();
        let plan = plan(&choices, &chipnet_node());
        assert!(
            text(&plan).contains(",p2p=<share address>"),
            "{}",
            text(&plan)
        );
        assert!(!text(&plan).contains("tp2pool:"));
        assert_eq!(plan.share_address, None);
    }

    #[test]
    fn test_the_typed_share_owner_is_shown_under_the_share_prefix() {
        let mut choices = choices(Device::Sv2, Templates::ThisInstance);
        choices.share_owner = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr".to_string();
        let shown = plan(&choices, &chipnet_node()).share_address;
        let share = share_address(&choices.share_owner, Some(Network::Chipnet))
            .unwrap()
            .unwrap();
        assert!(share.starts_with("tp2pool:q"), "{share}");
        assert_eq!(shown, Some(share));

        // One wrong character: nothing is shown, and the problem says why.
        choices.share_owner = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hq".to_string();
        let plan = plan(&choices, &chipnet_node());
        assert_eq!(plan.share_address, None);
        assert!(!plan.problems.is_empty());
    }

    #[test]
    fn test_a_direct_miner_gets_the_url_with_the_pinned_key_and_its_identity() {
        let mut choices = choices(Device::Sv2, Templates::ThisInstance);
        choices.payout = "bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t".to_string();
        choices.share_owner = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr".to_string();
        let plan = plan(&choices, &chipnet_node());
        let share = share_address(&choices.share_owner, Some(Network::Chipnet))
            .unwrap()
            .unwrap();
        assert_eq!(plan.route, Route::Direct);
        assert!(plan.problems.is_empty(), "{:?}", plan.problems);
        let text = text(&plan);
        assert!(text.contains("URL:  stratum2+tcp://pool.example:3338/9aw8key"));
        assert!(text.contains(&format!(
            "User: bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t.rig1,p2p={share}"
        )));
    }

    #[test]
    fn test_an_sv1_miner_goes_through_pickaxe() {
        let mut choices = choices(Device::Sv1, Templates::ThisInstance);
        choices.pickaxe_host = "192.168.1.20".to_string();
        let plan = plan(&choices, &chipnet_node());
        let text = text(&plan);
        assert!(text.contains(
            "pickaxe stratum-v2 serve --sv1-listen 192.168.1.20:3333 --upstream pool.example:3338 \
             --upstream-key 9aw8key --upstream-user <payout address>.rig1,p2p=<share address>"
        ));
        assert!(text.contains("URL:      stratum+tcp://192.168.1.20:3333"));
        assert!(!text.contains("--job-declaration"));
    }

    #[test]
    fn test_knuth_declares_to_this_nodes_one_port_in_the_chosen_mode() {
        let mut choices = choices(Device::Sv2, Templates::Knuth);
        choices.jd_mode = JdMode::CoinbaseOnly;
        let plan = plan(&choices, &chipnet_node());
        let text = text(&plan);
        assert_eq!(plan.route, Route::Knuth);
        assert!(text.contains("sv2.jd.mining_address              = pool.example:3338"));
        assert!(text.contains("sv2.jd.jds_address                 = pool.example:3338"));
        assert!(text.contains("sv2.jd.jds_authority_public_key    = 9aw8key"));
        assert!(text.contains("sv2.jd.mode                        = coinbase-only"));
        assert!(
            plan.notes
                .iter()
                .any(|note| note.starts_with("Coinbase-Only: your transactions stay"))
        );
        assert!(
            !plan
                .notes
                .iter()
                .any(|note| note.contains("sv2_coinbase_only_from") || note.contains("operator"))
        );
    }

    // Pickaxe translates for an SV1 device and mines at Knuth, on Pickaxe's
    // computer unless another address is typed; Knuth declares the jobs.
    #[test]
    fn test_an_sv1_miner_with_knuth_goes_through_pickaxe_to_knuth() {
        let mut choices = choices(Device::Sv1, Templates::Knuth);
        let local = plan(&choices, &chipnet_node());
        assert_eq!(local.route, Route::PickaxeToKnuth);
        assert!(text(&local).contains("sv2.bind                           = 127.0.0.1"));
        assert!(text(&local).contains(
            "--sv1-listen 0.0.0.0:3333 --upstream 127.0.0.1:8442 --upstream-key <Knuth key>"
        ));
        assert!(text(&local).contains("User:     rig1"));
        assert!(!text(&local).contains("--job-declaration"));
        choices.knuth_host = "192.168.1.30".to_string();
        let remote = plan(&choices, &chipnet_node());
        assert!(text(&remote).contains("sv2.bind                           = 192.168.1.30"));
        assert!(text(&remote).contains("--upstream 192.168.1.30:8442"));
    }

    /// Pickaxe and Knuth read an address where they listen, and nothing else.
    #[test]
    fn test_a_computer_given_by_its_name_listens_at_every_address() {
        let mut choices = choices(Device::Sv1, Templates::Knuth);
        choices.pickaxe_host = "pickaxe.lan".to_string();
        choices.knuth_host = "knuth.lan".to_string();
        let text = text(&plan(&choices, &chipnet_node()));
        assert!(text.contains("sv2.bind                           = 0.0.0.0"));
        assert!(text.contains("--sv1-listen 0.0.0.0:3333 --upstream knuth.lan:8442 "));
        assert!(text.contains("URL:      stratum+tcp://pickaxe.lan:3333"));
    }

    #[test]
    fn test_pickaxe_reads_a_bchn_or_bchd_from_its_setup() {
        let mut choices = choices(Device::Sv2, Templates::OtherNode);
        let coinbase_only = plan(&choices, &chipnet_node());
        let text_coinbase_only = text(&coinbase_only);
        assert!(text_coinbase_only.contains("--listen 0.0.0.0:3336"));
        assert!(text_coinbase_only.contains("--job-declaration coinbase"));
        assert!(!text_coinbase_only.contains("--template-provider"));
        assert!(
            coinbase_only
                .notes
                .iter()
                .any(|note| note.contains("Pickaxe's setup"))
        );

        choices.jd_mode = JdMode::FullTemplate;
        let full_template = text(&plan(&choices, &chipnet_node()));
        assert!(full_template.contains("--job-declaration full"));
    }

    #[test]
    fn test_the_same_key_for_payout_and_shares_is_pointed_out() {
        let mut choices = choices(Device::Sv2, Templates::ThisInstance);
        choices.payout = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr".to_string();
        choices.share_owner = choices.payout.clone();
        let plan = plan(&choices, &chipnet_node());
        assert!(
            plan.notes
                .iter()
                .any(|note| note.contains("one key owns both"))
        );
    }

    #[test]
    fn test_a_node_whose_network_is_unknown_keeps_the_placeholders() {
        let mut choices = choices(Device::Sv2, Templates::ThisInstance);
        choices.payout = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr".to_string();
        let plan = plan(&choices, &Node::default());
        let text = text(&plan);
        assert!(text.contains("stratum2+tcp://<this public P2Pool instance>:<sv2 port>"));
        assert!(text.contains("User: <payout address>.rig1,p2p=<share address>"));
        assert!(!plan.problems.is_empty());
        assert!(
            !plan
                .notes
                .iter()
                .any(|note| note.contains("no authority key"))
        );
    }

    // Pickaxe refuses an upstream without its key, and Knuth's Job
    // Declaration always uses Noise: a node without a key is said to be out
    // of their reach, and only the direct way has no problem.
    #[test]
    fn test_a_node_without_an_authority_key_is_out_of_reach_of_pickaxe_and_knuth() {
        let node = Node {
            authority_key: None,
            ..chipnet_node()
        };
        let direct = plan(&choices(Device::Sv2, Templates::ThisInstance), &node);
        assert!(direct.problems.is_empty());
        assert!(!text(&direct).contains("Key:"));
        assert!(
            direct
                .notes
                .iter()
                .any(|note| note.contains("not encrypted"))
        );
        for (device, templates, via_pickaxe, client) in [
            (Device::Sv1, Templates::ThisInstance, false, "Pickaxe"),
            (Device::Sv2, Templates::Knuth, false, "Knuth"),
            (Device::Sv2, Templates::Knuth, true, "Knuth"),
            (Device::Sv1, Templates::Knuth, false, "Knuth"),
            (Device::Sv1, Templates::OtherNode, false, "Pickaxe"),
        ] {
            let mut choices = choices(device, templates);
            choices.via_pickaxe = via_pickaxe;
            let plan = plan(&choices, &node);
            assert_eq!(plan.problems.len(), 1, "{:?}", plan.route);
            assert!(plan.problems[0].contains("no Stratum V2 authority key"));
            assert!(plan.problems[0].contains(client));
            assert_eq!(
                plan.problems[0].contains("mine at it straight"),
                device == Device::Sv2,
                "{:?}",
                plan.route
            );
        }
    }

    // The WebAssembly build mirrors the wallet crate's CashAddr code; both
    // must give the same share address for every network and many keys.
    #[test]
    fn test_the_conversion_matches_the_wallet_crate() {
        use p2poolv2_wallet::bch_share::{
            BchShareAddress, BchShareNetwork, CashAddrType, encode_cashaddr,
        };
        let networks = [
            (Network::Mainnet, BchShareNetwork::Mainnet),
            (Network::Chipnet, BchShareNetwork::Chipnet),
            (Network::Scalenet, BchShareNetwork::Scalenet),
            (Network::Regtest, BchShareNetwork::Regtest),
        ];
        for seed in 0u8..64 {
            let mut hash = [0u8; 20];
            for (index, byte) in hash.iter_mut().enumerate() {
                *byte = seed
                    .wrapping_mul(31)
                    .wrapping_add(index as u8)
                    .wrapping_mul(97);
            }
            for (network, wallet_network) in networks {
                let receiving = encode_cashaddr(
                    network.payout_prefix(),
                    CashAddrType::PayToPublicKeyHash,
                    &hash,
                );
                assert_eq!(
                    receiving,
                    encode(network.payout_prefix(), P2PKH_VERSION, &hash)
                );
                assert_eq!(
                    share_address(&receiving, Some(network)),
                    Ok(Some(BchShareAddress::new(wallet_network, hash).encode()))
                );
            }
        }
    }
}
