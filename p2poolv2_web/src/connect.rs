// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The settings builder on the Help page. From the miner's device, who builds
//! the block template and the miner's addresses, it prints the settings for
//! one of the five ways a miner connects (`docs/connecting-a-miner.md`).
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

const NODE_PLACEHOLDER: &str = "<this node>";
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

/// Who builds the block template the device hashes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Templates {
    /// The P2Pool node, for a miner with no node of its own.
    ThisNode,
    /// The miner's own Knuth.
    Knuth,
    /// The miner's own BCHN or BCHD, read by Pickaxe.
    OtherNode,
}

/// The Job Declaration mode, when the miner's node builds the template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JdMode {
    /// The transactions go to the P2Pool node too, which checks the block.
    FullTemplate,
    /// Only the coinbase goes to the P2Pool node.
    CoinbaseOnly,
}

/// The five ways a miner connects, numbered as in
/// `docs/connecting-a-miner.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// 1. A Stratum V2 device straight to the P2Pool node.
    Direct,
    /// 2. A Stratum V2 device through Pickaxe.
    PickaxeSv2,
    /// 3. A Stratum V1 device through Pickaxe.
    PickaxeSv1,
    /// 4. A Stratum V2 device through the miner's Knuth.
    Knuth,
    /// 5. Either device through Pickaxe, with the miner's node's templates.
    PickaxeTemplates,
}

impl Route {
    /// The way for a device and template source. `via_pickaxe` matters only
    /// for a Stratum V2 device with no node of its own.
    pub fn of(device: Device, templates: Templates, via_pickaxe: bool) -> Self {
        match (device, templates) {
            (Device::Sv2, Templates::ThisNode) if via_pickaxe => Route::PickaxeSv2,
            (Device::Sv2, Templates::ThisNode) => Route::Direct,
            (Device::Sv1, Templates::ThisNode) => Route::PickaxeSv1,
            (Device::Sv2, Templates::Knuth) => Route::Knuth,
            (Device::Sv1, Templates::Knuth) | (_, Templates::OtherNode) => Route::PickaxeTemplates,
        }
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
    /// The path the work takes, such as `SV1 miner → Pickaxe → this node`.
    pub path: String,
    pub blocks: Vec<Block>,
    pub notes: Vec<String>,
    /// Inputs the builder can't use, each with what to change.
    pub problems: Vec<String>,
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
    let pickaxe = Pickaxe {
        upstream: &upstream,
        key,
        identity: &identity,
    };
    let pickaxe_host = given(&choices.pickaxe_host);
    let knuth_host = given(&choices.knuth_host);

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
                     between your miner and this node from taking the work."
                        .to_string(),
                );
            } else if keyless {
                notes.push(
                    "This node has no authority key, so its Stratum V2 port is not encrypted: \
                     mine at it only over a network you trust."
                        .to_string(),
                );
            }
            let key_line = if keyless {
                String::new()
            } else {
                format!("\nKey:  {key}")
            };
            (
                "SV2 miner → this node".to_string(),
                vec![Block {
                    title: "Your SV2 miner".to_string(),
                    body: format!(
                        "URL:  {url}\nHost: {host}\nPort: {port}{key_line}\nUser: {identity}"
                    ),
                }],
            )
        }
        Route::PickaxeSv2 => {
            notes.push(
                "Pickaxe's own key is on its dashboard: press i for Connection info.".to_string(),
            );
            (
                "SV2 miner → Pickaxe → this node".to_string(),
                vec![
                    pickaxe.block(&Listen::Sv2(pickaxe_host), None),
                    sv2_device_block(
                        &format!(
                            "stratum2+tcp://{}:{PICKAXE_SV2_PORT}/<Pickaxe key>",
                            pickaxe_host.unwrap_or(PICKAXE_HOST_PLACEHOLDER)
                        ),
                        &device_user,
                    ),
                ],
            )
        }
        Route::PickaxeSv1 => {
            notes.push(
                "Pickaxe mines at this node under --upstream-user; the device's user only \
                 names the worker."
                    .to_string(),
            );
            (
                "SV1 miner → Pickaxe → this node".to_string(),
                vec![
                    pickaxe.block(&Listen::Sv1(pickaxe_host), None),
                    sv1_device_block(pickaxe_host, &device_user),
                ],
            )
        }
        Route::Knuth => {
            notes.push(
                "Knuth prints its own authority key when it starts. sv2.mining.address is \
                 where blocks pay while this node can't be reached."
                    .to_string(),
            );
            notes.push(jd_mode_note(choices.jd_mode));
            (
                "SV2 miner → your Knuth → this node (Job Declaration)".to_string(),
                vec![
                    Block {
                        title: "Knuth's config".to_string(),
                        body: knuth_jd_config(
                            knuth_host,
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
                        if worker.is_empty() { "rig" } else { worker },
                    ),
                ],
            )
        }
        Route::PickaxeTemplates => {
            let listen = match choices.device {
                Device::Sv1 => Listen::Sv1(pickaxe_host),
                Device::Sv2 => Listen::Sv2(pickaxe_host),
            };
            let device = match choices.device {
                Device::Sv1 => sv1_device_block(pickaxe_host, &device_user),
                Device::Sv2 => sv2_device_block(
                    &format!(
                        "stratum2+tcp://{}:{PICKAXE_SV2_PORT}/<Pickaxe key>",
                        pickaxe_host.unwrap_or(PICKAXE_HOST_PLACEHOLDER)
                    ),
                    &device_user,
                ),
            };
            let miner = match choices.device {
                Device::Sv1 => "SV1 miner",
                Device::Sv2 => "SV2 miner",
            };
            let mut blocks = Vec::new();
            let (source, provider) = if choices.templates == Templates::Knuth {
                let (config, provider) = knuth_provider(knuth_host);
                blocks.push(Block {
                    title: "Knuth's config".to_string(),
                    body: config,
                });
                ("your Knuth", Some(provider))
            } else {
                notes.push(
                    "Save your BCHN or BCHD in Pickaxe's setup first (run pickaxe), as for \
                     solo mining. It finds a BCHN on the same computer by its cookie."
                        .to_string(),
                );
                ("your node", None)
            };
            blocks.push(pickaxe.block(&listen, Some((choices.jd_mode, provider.as_deref()))));
            blocks.push(device);
            notes.push(jd_mode_note(choices.jd_mode));
            (
                format!(
                    "{miner} → Pickaxe, with templates from {source} → this node (Job Declaration)"
                ),
                blocks,
            )
        }
    };
    // Pickaxe needs the pool's key to start, and Knuth's Job Declaration
    // always connects over Noise, so neither reaches a node without one.
    if keyless && route != Route::Direct {
        let client = if route == Route::Knuth {
            "Knuth's Job Declaration"
        } else {
            "Pickaxe"
        };
        let other_way = if choices.device == Device::Sv2 {
            " An SV2 device can still mine at it straight, with this node building the template."
        } else {
            ""
        };
        problems.push(format!(
            "This node has no Stratum V2 authority key, and {client} connects only to a pool \
             node that has one: ask the node's operator to set one.{other_way}"
        ));
    }
    if node.network.is_none() {
        problems.push("This page doesn't know the node's network yet.".to_string());
    }
    Plan {
        route,
        path,
        blocks,
        notes,
        problems,
    }
}

/// The Pickaxe command's parts that every Pickaxe way shares.
struct Pickaxe<'a> {
    upstream: &'a str,
    key: &'a str,
    identity: &'a str,
}

/// Where Pickaxe listens for the devices, and on which computer address.
enum Listen<'a> {
    Sv1(Option<&'a str>),
    Sv2(Option<&'a str>),
}

impl Pickaxe<'_> {
    /// The `pickaxe stratum-v2 serve` command on one line, so it pastes the
    /// same in every shell. `jd` adds Job Declaration in its mode, with a
    /// Template Provider when one serves the templates.
    fn block(&self, listen: &Listen<'_>, jd: Option<(JdMode, Option<&str>)>) -> Block {
        let listen = match listen {
            Listen::Sv1(host) => format!(
                "--sv1-listen {}:{PICKAXE_SV1_PORT}",
                host.unwrap_or("0.0.0.0")
            ),
            Listen::Sv2(host) => {
                format!("--listen {}:{PICKAXE_SV2_PORT}", host.unwrap_or("0.0.0.0"))
            }
        };
        let mut command = format!(
            "pickaxe stratum-v2 serve {listen} --upstream {} --upstream-key {} --upstream-user {}",
            self.upstream, self.key, self.identity
        );
        if let Some((mode, provider)) = jd {
            command.push_str(match mode {
                JdMode::FullTemplate => " --job-declaration full",
                JdMode::CoinbaseOnly => " --job-declaration coinbase",
            });
            if let Some(provider) = provider {
                command.push_str(" --template-provider ");
                command.push_str(provider);
            }
        }
        Block {
            title: "Pickaxe".to_string(),
            body: command,
        }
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

/// Knuth's settings for way 4: its Mining Protocol server for the devices,
/// and its Job Declaration client, whose two connections both go to this
/// node's one Stratum V2 port.
fn knuth_jd_config(
    knuth_host: Option<&str>,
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
         sv2.bind                           = {}\n\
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
         sv2.jd.mode                        = {mode}",
        knuth_host.unwrap_or("0.0.0.0"),
    )
}

/// Knuth's settings as Pickaxe's Template Provider, and the
/// `--template-provider` address. A Knuth on the same computer serves plain
/// frames on localhost; one on another computer encrypts them, and Pickaxe
/// pins its key.
fn knuth_provider(knuth_host: Option<&str>) -> (String, String) {
    match knuth_host.filter(|host| !is_loopback(host)) {
        None => (
            format!("sv2.enabled = true\nsv2.bind    = 127.0.0.1\nsv2.port    = {KNUTH_SV2_PORT}"),
            format!("sv2tp://127.0.0.1:{KNUTH_SV2_PORT}"),
        ),
        Some(host) => (
            format!(
                "sv2.enabled = true\nsv2.bind    = {host}\nsv2.port    = {KNUTH_SV2_PORT}\nsv2.noise   = true"
            ),
            format!("sv2tp://{host}:{KNUTH_SV2_PORT}/<Knuth key>"),
        ),
    }
}

fn jd_mode_note(mode: JdMode) -> String {
    match mode {
        JdMode::FullTemplate => "Full-Template: your node sends its transactions too, and this \
                                 node checks the whole block. Every P2Pool node takes it."
            .to_string(),
        JdMode::CoinbaseOnly => "Coinbase-Only: this node never sees your transactions, so it \
                                 takes Coinbase-Only only from the addresses its operator lists \
                                 (sv2_coinbase_only_from). Ask the operator to add yours first."
            .to_string(),
    }
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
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
            "The payout address is for another network: this node pays {}: addresses.",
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
            "The share owner is for another network: on this node it is a {}: or {}: address.",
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
            jd_mode: JdMode::FullTemplate,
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
    fn test_every_device_and_template_source_has_its_way() {
        use Device::*;
        use Templates::*;
        assert_eq!(Route::of(Sv2, ThisNode, false), Route::Direct);
        assert_eq!(Route::of(Sv2, ThisNode, true), Route::PickaxeSv2);
        assert_eq!(Route::of(Sv1, ThisNode, false), Route::PickaxeSv1);
        assert_eq!(Route::of(Sv1, ThisNode, true), Route::PickaxeSv1);
        assert_eq!(Route::of(Sv2, Knuth, false), Route::Knuth);
        assert_eq!(Route::of(Sv2, Knuth, true), Route::Knuth);
        assert_eq!(Route::of(Sv1, Knuth, false), Route::PickaxeTemplates);
        assert_eq!(Route::of(Sv2, OtherNode, false), Route::PickaxeTemplates);
        assert_eq!(Route::of(Sv1, OtherNode, true), Route::PickaxeTemplates);
    }

    #[test]
    fn test_the_share_address_is_never_filled_in_from_the_payout() {
        let mut choices = choices(Device::Sv2, Templates::ThisNode);
        choices.payout = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr".to_string();
        let plan = plan(&choices, &chipnet_node());
        assert!(
            text(&plan).contains(",p2p=<share address>"),
            "{}",
            text(&plan)
        );
        assert!(!text(&plan).contains("tp2pool:"));
    }

    #[test]
    fn test_a_direct_miner_gets_the_url_with_the_pinned_key_and_its_identity() {
        let mut choices = choices(Device::Sv2, Templates::ThisNode);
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
        let mut choices = choices(Device::Sv1, Templates::ThisNode);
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
                .any(|note| note.contains("sv2_coinbase_only_from"))
        );
    }

    #[test]
    fn test_an_sv1_miner_with_knuth_takes_its_templates_through_pickaxe() {
        let mut choices = choices(Device::Sv1, Templates::Knuth);
        let local = plan(&choices, &chipnet_node());
        assert_eq!(local.route, Route::PickaxeTemplates);
        assert!(
            text(&local)
                .contains("--job-declaration full --template-provider sv2tp://127.0.0.1:8442")
        );
        choices.knuth_host = "192.168.1.30".to_string();
        let remote = plan(&choices, &chipnet_node());
        assert!(
            text(&remote).contains("--template-provider sv2tp://192.168.1.30:8442/<Knuth key>")
        );
        assert!(text(&remote).contains("sv2.noise   = true"));
    }

    #[test]
    fn test_pickaxe_reads_a_bchn_or_bchd_from_its_setup() {
        let plan = plan(&choices(Device::Sv2, Templates::OtherNode), &chipnet_node());
        let text = text(&plan);
        assert!(text.contains("--listen 0.0.0.0:3336"));
        assert!(text.contains("--job-declaration full"));
        assert!(!text.contains("--template-provider"));
        assert!(
            plan.notes
                .iter()
                .any(|note| note.contains("Pickaxe's setup"))
        );
    }

    #[test]
    fn test_the_same_key_for_payout_and_shares_is_pointed_out() {
        let mut choices = choices(Device::Sv2, Templates::ThisNode);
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
        let mut choices = choices(Device::Sv2, Templates::ThisNode);
        choices.payout = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr".to_string();
        let plan = plan(&choices, &Node::default());
        let text = text(&plan);
        assert!(text.contains("stratum2+tcp://<this node>:<sv2 port>"));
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
        let direct = plan(&choices(Device::Sv2, Templates::ThisNode), &node);
        assert!(direct.problems.is_empty());
        assert!(!text(&direct).contains("Key:"));
        assert!(
            direct
                .notes
                .iter()
                .any(|note| note.contains("not encrypted"))
        );
        for (device, templates, via_pickaxe, client) in [
            (Device::Sv2, Templates::ThisNode, true, "Pickaxe"),
            (Device::Sv1, Templates::ThisNode, false, "Pickaxe"),
            (Device::Sv2, Templates::Knuth, false, "Knuth"),
            (Device::Sv1, Templates::Knuth, false, "Pickaxe"),
            (Device::Sv2, Templates::OtherNode, false, "Pickaxe"),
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
