// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The settings builder of the Help page: from the miner's device, who builds
//! the block template and the miner's addresses, the settings for that setup
//! (`docs/connecting-a-miner.md`).
//!
//! It works from what the form sent and what this node says about itself, and
//! keeps neither. The addresses are read by the decoder that reads them when
//! the miner connects, so settings shown here are settings this node takes.
//!
//! The share address only ever comes from the address the miner types as its
//! owner, never from the payout address
//! (`docs/architecture/address-format.md`).

use p2poolv2_lib::address::bch_share::{self, BchShareAddress};
use p2poolv2_lib::address::payout_address::PayoutAddress;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::config::cashaddr::{self, CashAddrError};
use serde::Deserialize;
use std::net::Ipv4Addr;

#[cfg(test)]
mod tests;

/// The port Pickaxe serves Stratum V1 devices on in these settings, as its
/// own documentation uses.
const PICKAXE_SV1_PORT: u16 = 3333;
/// The port Pickaxe serves Stratum V2 devices on.
const PICKAXE_SV2_PORT: u16 = 3336;
/// What makes Pickaxe mine on chipnet. Without it Pickaxe is on mainnet, and
/// a chipnet node refuses the channel of Pickaxe's own donation.
pub(super) const PICKAXE_ON_CHIPNET: &str = "--chipnet ";

/// What tells Pickaxe to mine on `network`. `None` for the networks it does not
/// know, which are there for tests.
fn pickaxe_network(network: BitcoinCashNetwork) -> Option<&'static str> {
    match network {
        BitcoinCashNetwork::Mainnet => Some(""),
        BitcoinCashNetwork::Chipnet => Some(PICKAXE_ON_CHIPNET),
        BitcoinCashNetwork::Regtest | BitcoinCashNetwork::Scalenet => None,
    }
}

/// Knuth's Stratum V2 port, its default.
const KNUTH_SV2_PORT: u16 = 8442;

/// The protocol the mining device speaks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Device {
    #[default]
    Sv2,
    Sv1,
}

/// Who builds the block template the device hashes. Either way the miner
/// mines at this public P2Pool instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Templates {
    /// This public P2Pool instance, for a miner with no node of its own.
    #[default]
    ThisInstance,
    /// The miner's own Stratum V2 node: Knuth.
    Knuth,
    /// The miner's own node without Stratum V2, BCHN or BCHD, read by
    /// Pickaxe.
    OtherNode,
}

/// The Job Declaration mode, when the miner's node builds the template.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JdMode {
    /// Only the coinbase goes to this public P2Pool instance.
    #[default]
    CoinbaseOnly,
    /// The transactions go to this public P2Pool instance too, which checks
    /// the block.
    FullTemplate,
}

/// What the miner chose and typed, as the form sends it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct Choices {
    pub(crate) device: Device,
    pub(crate) templates: Templates,
    /// Counts only where Pickaxe is optional.
    pub(crate) via_pickaxe: bool,
    pub(crate) jd_mode: JdMode,
    pub(crate) payout: String,
    pub(crate) share_owner: String,
    pub(crate) worker: String,
    pub(crate) pickaxe_host: String,
    pub(crate) knuth_host: String,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            device: Device::default(),
            templates: Templates::default(),
            via_pickaxe: false,
            jd_mode: JdMode::default(),
            payout: String::new(),
            share_owner: String::new(),
            worker: "rig1".to_string(),
            pickaxe_host: String::new(),
            knuth_host: String::new(),
        }
    }
}

/// What this node says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Instance {
    pub(crate) network: BitcoinCashNetwork,
    /// The host and the Stratum V2 port that miners reach it at.
    pub(crate) host: String,
    pub(crate) sv2_port: String,
    pub(crate) authority_key: Option<String>,
    /// Whether its operator set the owner of every share mined here. A miner
    /// that names another is refused.
    pub(crate) owns_the_shares: bool,
    /// Whether it takes [`JdMode::CoinbaseOnly`]. It always takes the other.
    pub(crate) takes_coinbase_only: bool,
}

/// The path the work takes, as `docs/connecting-a-miner.md` describes it.
///
/// Pickaxe, the miner manager and SV2-to-SV1 translator, sits in front of
/// whatever the devices mine at: this public P2Pool instance, or the miner's
/// Knuth. It declares jobs itself only for a node without Stratum V2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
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
    /// A Stratum V1 device needs Pickaxe to translate, and a BCHN or BCHD
    /// speaks no Stratum V2, so Pickaxe reads it and declares the jobs. Only a
    /// Stratum V2 device on the miner's Knuth has the choice.
    fn of(choices: &Choices) -> Self {
        match (choices.templates, choices.device) {
            (Templates::ThisInstance, Device::Sv2) => Route::Direct,
            (Templates::ThisInstance, Device::Sv1) => Route::PickaxeToInstance,
            (Templates::Knuth, Device::Sv2) if !choices.via_pickaxe => Route::Knuth,
            (Templates::Knuth, _) => Route::PickaxeToKnuth,
            (Templates::OtherNode, _) => Route::PickaxeDeclares,
        }
    }

    /// Who connects to this public P2Pool instance, by the names of those that
    /// connect only to one with an authority key: Pickaxe does not start
    /// without one, and Knuth's Job Declaration and a Bitaxe always encrypt.
    fn client(self) -> &'static str {
        match self {
            Route::Direct => "a Bitaxe",
            Route::PickaxeToInstance | Route::PickaxeDeclares => "Pickaxe",
            Route::Knuth | Route::PickaxeToKnuth => "Knuth's Job Declaration",
        }
    }

    fn uses_pickaxe(self) -> bool {
        matches!(
            self,
            Route::PickaxeToInstance | Route::PickaxeToKnuth | Route::PickaxeDeclares
        )
    }

    fn uses_knuth(self) -> bool {
        matches!(self, Route::Knuth | Route::PickaxeToKnuth)
    }

    fn declares_jobs(self) -> bool {
        matches!(
            self,
            Route::Knuth | Route::PickaxeToKnuth | Route::PickaxeDeclares
        )
    }
}

/// One block of settings to copy, under its title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Block {
    pub(crate) title: &'static str,
    pub(crate) body: Body,
}

/// How a [`Block`] is copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Body {
    /// A command or a config file, copied as a whole.
    Text(String),
    /// What goes into the fields of a device's own settings page, each under
    /// the field's name and copied by itself.
    Fields(Vec<(&'static str, String)>),
}

/// What cannot be used as typed, or where this node stands in the way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Problem {
    /// The field of [`Choices`] to change, where that mends it.
    pub(crate) field: Option<&'static str>,
    /// What is wrong, and what to change.
    pub(crate) text: String,
}

/// The settings for the miner's way of connecting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    /// Who the work passes through, from the device to this node.
    pub(crate) path: Vec<&'static str>,
    pub(crate) blocks: Vec<Block>,
    pub(crate) notes: Vec<String>,
    pub(crate) problems: Vec<Problem>,
    /// The share owner under the share prefix, once a usable one is typed.
    pub(crate) share_address: Option<String>,
    /// The payout address, once a usable one is typed.
    pub(crate) payout_address: Option<String>,
}

/// The settings for `choices` at `instance`. What is missing or unusable
/// keeps its placeholder, and the unusable adds a problem.
pub(crate) fn settings(choices: &Choices, instance: &Instance) -> Settings {
    let mut problems = Vec::new();
    let payout = usable(
        "payout",
        payout_address(&choices.payout, instance.network),
        &mut problems,
    );
    let route = Route::of(choices);
    let mut notes = Vec::with_capacity(7);
    if choices.payout.trim().is_empty() {
        notes.push(NO_PAYOUT_NOTE.to_string());
    }
    //* The form shows no field for the owner where the operator set one.
    let share = if instance.owns_the_shares {
        None
    } else {
        let typed = share_address(&choices.share_owner, instance.network);
        let share = usable("share_owner", typed, &mut problems);
        notes.extend(share_owner_note(choices, payout.as_ref(), share));
        share
    };
    let worker = usable("worker", worker_name(&choices.worker), &mut problems);
    let mut typed_host = |field, program, typed, is_used: bool| {
        let host = if is_used {
            computer(program, typed)
        } else {
            Ok(None)
        };
        usable(field, host, &mut problems)
    };
    let pickaxe_host = typed_host(
        "pickaxe_host",
        "Pickaxe",
        &choices.pickaxe_host,
        route.uses_pickaxe(),
    );
    let knuth_host = typed_host(
        "knuth_host",
        "Knuth",
        &choices.knuth_host,
        route.uses_knuth(),
    );
    if matches!(instance.host.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
        notes.push(LOCAL_HOST_NOTE.to_string());
    }
    if instance.authority_key.is_none() {
        problems.push(Problem {
            field: None,
            text: no_key_problem(route),
        });
    }

    let payout = payout.and_then(|payout| payout.cashaddr(instance.network.share_network()));
    if let Some(payout) = &payout
        && !is_same_address(payout, &choices.payout)
    {
        notes.push(TOKEN_AWARE_NOTE.to_string());
    }
    let share_address = share.map(BchShareAddress::encode);
    let parts = Parts {
        choices,
        network: instance.network,
        authority_key: instance.authority_key.as_deref(),
        host: &instance.host,
        sv2_port: &instance.sv2_port,
        route,
        payout: payout
            .clone()
            .unwrap_or_else(|| "<payout address>".to_string()),
        share: (!instance.owns_the_shares).then(|| {
            share_address
                .clone()
                .unwrap_or_else(|| "<share address>".to_string())
        }),
        jd_mode: if instance.takes_coinbase_only {
            choices.jd_mode
        } else {
            JdMode::FullTemplate
        },
        worker,
        pickaxe_host,
        knuth_host,
    };
    notes.extend(parts.notes());
    Settings {
        path: parts.path(),
        blocks: parts.blocks(),
        notes,
        problems,
        share_address,
        payout_address: payout,
    }
}

/// What was read from `field`, or nothing, with what is wrong with it among
/// `problems`.
fn usable<T>(
    field: &'static str,
    read: Result<Option<T>, String>,
    problems: &mut Vec<Problem>,
) -> Option<T> {
    read.unwrap_or_else(|text| {
        problems.push(Problem {
            field: Some(field),
            text,
        });
        None
    })
}

/// What the choice of a share owner asks for: one of the miner's own, and
/// better not the payout address.
fn share_owner_note(
    choices: &Choices,
    payout: Option<&PayoutAddress>,
    share: Option<BchShareAddress>,
) -> Option<String> {
    if choices.share_owner.trim().is_empty() {
        return Some(NO_SHARE_OWNER_NOTE.to_string());
    }
    let has_one_key = payout?.as_script() == share?.script_pubkey().as_script();
    has_one_key.then(|| ONE_KEY_NOTE.to_string())
}

/// Whether `typed` is the CashAddr `address`, its prefix and its capitals
/// aside.
fn is_same_address(address: &str, typed: &str) -> bool {
    let payload = |text: &str| {
        let text = text.trim().to_ascii_lowercase();
        text.split_once(':')
            .map_or(text.clone(), |(_, payload)| payload.to_string())
    };
    payload(address) == payload(typed)
}

const TOKEN_AWARE_NOTE: &str = "You typed the payout address in its form for tokens. The \
     settings have the plain form of the same address: blocks pay bitcoin cash, never tokens.";

const NO_PAYOUT_NOTE: &str = "Type your payout address too: until then the settings have a \
     placeholder where it goes.";

const NO_SHARE_OWNER_NOTE: &str = "Type an address of your own wallet as the share owner. It is \
     never filled in from the payout address.";

const ONE_KEY_NOTE: &str = "The share owner is your payout address, so one key owns both. A fresh \
     receiving address keeps the two apart, and an exchange's deposit address can never own \
     shares you can sell.";

const LOCAL_HOST_NOTE: &str = "You opened this page at an address that only its own computer \
     reaches. For a miner on another one, open it at the address that computer has on your network.";

const PINNED_KEY_NOTE: &str = "The key is this public P2Pool instance's own. Pinning it stops \
     anyone between your miner and the instance from taking the work.";

const KNUTH_NOTE: &str = "Knuth can serve miners only in a version after v1.11.0. It prints its \
     own authority key when it starts. sv2.mining.address is where blocks pay while this public \
     P2Pool instance can't be reached.";

const PICKAXE_KEY_NOTE: &str =
    "Pickaxe's own key is on its dashboard: press i for Connection info.";

const PICKAXE_NODE_NOTE: &str = "Save your BCHN or BCHD in Pickaxe's setup first (run pickaxe), \
     as for solo mining. It finds a BCHN on the same computer by its cookie.";

const COINBASE_ONLY_NOTE: &str = "Coinbase-Only: your transactions stay on your own node, which \
     broadcasts the blocks it finds. A share that found a block is paid once that block is on the \
     chain.";

const FULL_TEMPLATE_NOTE: &str = "Full-Template: your own node sends its transactions too, and \
     this public P2Pool instance checks the whole block.";

fn no_key_problem(route: Route) -> String {
    let other_devices = match route {
        Route::Direct => {
            " A device that needs no encryption can mine here, over a network you trust."
        }
        _ => "",
    };
    format!(
        "This public P2Pool instance has no Stratum V2 authority key, and {} connects only to an \
         instance that has one: ask its operator to set one.{other_devices}",
        route.client()
    )
}

/// What the settings are put together from: each part as typed, or its
/// placeholder.
struct Parts<'a> {
    choices: &'a Choices,
    network: BitcoinCashNetwork,
    host: &'a str,
    sv2_port: &'a str,
    authority_key: Option<&'a str>,
    route: Route,
    payout: String,
    /// `None` where the operator set the owner, so that a miner names none.
    share: Option<String>,
    /// The mode chosen, or the one this node takes.
    jd_mode: JdMode,
    worker: Option<&'a str>,
    pickaxe_host: Option<&'a str>,
    knuth_host: Option<&'a str>,
}

impl Parts<'_> {
    /// `<payout address>.<worker>`, the user a miner is counted under.
    fn account(&self) -> String {
        match self.worker {
            Some(worker) => format!("{}.{worker}", self.payout),
            None => self.payout.clone(),
        }
    }

    /// The whole Stratum V2 user identity, with the owner of the shares.
    fn identity(&self) -> String {
        match &self.share {
            Some(share) => format!("{},p2p={share}", self.account()),
            None => self.account(),
        }
    }

    /// The user a device names at the miner's Knuth. The Job Declaration
    /// carries the payout and the share address, so its worker is enough.
    fn worker_at_knuth(&self) -> &str {
        self.worker.unwrap_or("rig")
    }

    /// This node as the upstream of whatever connects to it.
    fn instance(&self) -> String {
        format!("{}:{}", self.host, self.sv2_port)
    }

    fn instance_key(&self) -> &str {
        self.authority_key.unwrap_or("<SV2 authority pubkey>")
    }

    fn path(&self) -> Vec<&'static str> {
        const INSTANCE: &str = "this public P2Pool instance";
        const DECLARED: &str = "this public P2Pool instance (Job Declaration)";
        let miner = match self.choices.device {
            Device::Sv1 => "SV1 miner",
            Device::Sv2 => "SV2 miner",
        };
        match self.route {
            Route::Direct => vec![miner, INSTANCE],
            Route::PickaxeToInstance => vec![miner, "Pickaxe", INSTANCE],
            Route::Knuth => vec![miner, "your Knuth", DECLARED],
            Route::PickaxeToKnuth => vec![miner, "Pickaxe", "your Knuth", DECLARED],
            Route::PickaxeDeclares => vec![
                miner,
                "Pickaxe, with templates from your own node",
                DECLARED,
            ],
        }
    }

    fn blocks(&self) -> Vec<Block> {
        match self.route {
            Route::Direct => vec![self.direct_device()],
            Route::PickaxeToInstance => vec![
                self.pickaxe(&self.instance(), self.instance_key(), &self.identity()),
                self.device_at_pickaxe(&self.account()),
            ],
            Route::Knuth => vec![self.knuth("0.0.0.0"), self.device_at_knuth()],
            Route::PickaxeToKnuth => {
                //* Without an address, Knuth runs on Pickaxe's computer.
                let upstream = format!(
                    "{}:{KNUTH_SV2_PORT}",
                    self.knuth_host.unwrap_or("127.0.0.1")
                );
                vec![
                    self.knuth("127.0.0.1"),
                    self.pickaxe(&upstream, "<Knuth key>", self.worker_at_knuth()),
                    self.device_at_pickaxe(self.worker_at_knuth()),
                ]
            }
            Route::PickaxeDeclares => vec![
                self.declaring_pickaxe(),
                self.device_at_pickaxe(&self.account()),
            ],
        }
    }

    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::with_capacity(4);
        if self.route.uses_pickaxe() {
            notes.push(self.pickaxe_note());
            if pickaxe_network(self.network).is_none() {
                notes.push(format!(
                    "Pickaxe knows mainnet and chipnet only, and this public P2Pool instance is \
                     on {}: the command may not work here.",
                    self.network.name()
                ));
            }
        }
        match self.route {
            Route::Direct if self.authority_key.is_some() => {
                notes.push(PINNED_KEY_NOTE.to_string());
            }
            Route::Direct | Route::PickaxeToInstance => {}
            Route::Knuth | Route::PickaxeToKnuth => notes.push(KNUTH_NOTE.to_string()),
            Route::PickaxeDeclares => notes.push(PICKAXE_NODE_NOTE.to_string()),
        }
        if self.route.uses_pickaxe() && self.choices.device == Device::Sv2 {
            notes.push(PICKAXE_KEY_NOTE.to_string());
        }
        if self.route.declares_jobs() {
            let mode = match self.jd_mode {
                JdMode::CoinbaseOnly => COINBASE_ONLY_NOTE,
                JdMode::FullTemplate => FULL_TEMPLATE_NOTE,
            };
            notes.push(mode.to_string());
        }
        notes
    }

    /// What Pickaxe is there for, on a route that uses it.
    fn pickaxe_note(&self) -> String {
        let role = match self.choices.device {
            Device::Sv1 => "Pickaxe translates between your SV1 miner and Stratum V2",
            Device::Sv2 => "Pickaxe manages your SV2 miner",
        };
        let rest = match self.route {
            Route::PickaxeToKnuth => {
                ", and mines at your Knuth. Knuth builds the template and declares it to this \
                 public P2Pool instance."
            }
            Route::PickaxeDeclares => {
                ". Your BCHN or BCHD speaks no Stratum V2, so Pickaxe takes its templates and \
                 declares them to this public P2Pool instance itself."
            }
            Route::Direct | Route::PickaxeToInstance | Route::Knuth => {
                ", and mines at this public P2Pool instance under --upstream-user."
            }
        };
        format!("{role}{rest}")
    }

    fn direct_device(&self) -> Block {
        let url_key = self
            .authority_key
            .map(|key| format!("/{key}"))
            .unwrap_or_default();
        let url = format!("stratum2+tcp://{}{url_key}", self.instance());
        let mut fields = vec![
            ("URL", url),
            ("Host", self.host.to_string()),
            ("Port", self.sv2_port.to_string()),
        ];
        fields.extend(self.authority_key.map(|key| ("Key", key.to_string())));
        fields.push(("User", self.identity()));
        Block {
            title: "Your SV2 miner",
            body: Body::Fields(fields),
        }
    }

    fn device_at_knuth(&self) -> Block {
        sv2_device(
            self.knuth_host.unwrap_or("<Knuth computer's LAN address>"),
            KNUTH_SV2_PORT,
            "<Knuth key>",
            self.worker_at_knuth(),
        )
    }

    /// The device behind Pickaxe, which mines under its own `--upstream-user`
    /// whatever `user` the device names.
    fn device_at_pickaxe(&self, user: &str) -> Block {
        let host = self
            .pickaxe_host
            .unwrap_or("<Pickaxe computer's LAN address>");
        match self.choices.device {
            Device::Sv1 => Block {
                title: "Your SV1 miner",
                body: Body::Fields(vec![
                    ("URL", format!("stratum+tcp://{host}:{PICKAXE_SV1_PORT}")),
                    ("User", user.to_string()),
                    ("Password", "x".to_string()),
                ]),
            },
            Device::Sv2 => sv2_device(host, PICKAXE_SV2_PORT, "<Pickaxe key>", user),
        }
    }

    fn pickaxe(&self, upstream: &str, key: &str, user: &str) -> Block {
        Block {
            title: "Pickaxe",
            body: Body::Text(self.pickaxe_command(upstream, key, user)),
        }
    }

    /// The `pickaxe stratum-v2 serve` command on one line, so it pastes the
    /// same in every shell.
    fn pickaxe_command(&self, upstream: &str, key: &str, user: &str) -> String {
        let host = self.pickaxe_host.map_or("0.0.0.0", listen_address);
        let listen = match self.choices.device {
            Device::Sv1 => format!("--sv1-listen {host}:{PICKAXE_SV1_PORT}"),
            Device::Sv2 => format!("--listen {host}:{PICKAXE_SV2_PORT}"),
        };
        let network = pickaxe_network(self.network).unwrap_or_default();
        format!(
            "pickaxe stratum-v2 serve {network}{listen} --upstream {upstream} \
             --upstream-key {key} --upstream-user {user}"
        )
    }

    /// [`Self::pickaxe`] at this node, declaring the jobs itself.
    fn declaring_pickaxe(&self) -> Block {
        let mode = match self.jd_mode {
            JdMode::CoinbaseOnly => "coinbase",
            JdMode::FullTemplate => "full",
        };
        let command = self.pickaxe_command(&self.instance(), self.instance_key(), &self.identity());
        Block {
            title: "Pickaxe",
            body: Body::Text(format!("{command} --job-declaration {mode}")),
        }
    }

    /// Knuth's settings: its Mining Protocol server, for the devices or
    /// Pickaxe, and its Job Declaration client, whose two connections both go
    /// to this node's one Stratum V2 port. It listens on `bind` unless the
    /// miner typed the address of its computer.
    fn knuth(&self, bind: &str) -> Block {
        let mode = match self.jd_mode {
            JdMode::CoinbaseOnly => "coinbase-only",
            JdMode::FullTemplate => "full-template",
        };
        let upstream = self.instance();
        let key = self.instance_key();
        Block {
            title: "Knuth's config",
            body: Body::Text(format!(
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
                 sv2.jd.mode                        = {mode}",
                bind = self.knuth_host.map_or(bind, listen_address),
                payout = self.payout,
                identity = self.identity(),
            )),
        }
    }
}

fn sv2_device(host: &str, port: u16, key: &str, user: &str) -> Block {
    Block {
        title: "Your SV2 miner",
        body: Body::Fields(vec![
            ("URL", format!("stratum2+tcp://{host}:{port}/{key}")),
            ("User", user.to_string()),
        ]),
    }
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

/// The worker name typed, `None` when there is none. It goes into a command
/// line and a user identity, so it is kept to what means nothing in either.
fn worker_name(typed: &str) -> Result<Option<&str>, String> {
    let typed = typed.trim();
    let is_plain =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.');
    if typed.chars().all(is_plain) {
        Ok(given(typed))
    } else {
        Err("A worker name has only letters, digits, dots, hyphens and underscores.".to_string())
    }
}

/// The host name or IPv4 address of the computer `program` runs on, `None`
/// when nothing was typed. A port typed with it would end up beside the one
/// the settings add, and so would an IPv6 address.
fn computer<'a>(program: &str, typed: &'a str) -> Result<Option<&'a str>, String> {
    let typed = typed.trim();
    let is_in_a_name =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '-' | '.');
    //* A name has a letter: digits and dots alone are a mistyped address.
    let is_name = typed.chars().all(is_in_a_name) && typed.contains(char::is_alphabetic);
    if typed.is_empty() || is_name || typed.parse::<Ipv4Addr>().is_ok() {
        Ok(given(typed))
    } else {
        Err(format!(
            "The address of the {program} computer is an IP address, such as 192.168.1.20, or \
             a host name, without a port."
        ))
    }
}

fn given(typed: &str) -> Option<&str> {
    (!typed.is_empty()).then_some(typed)
}

/// The payout typed, `None` when nothing was. Any type P2Pool pays: P2PKH,
/// P2SH and P2SH32, plain or token-aware.
fn payout_address(
    typed: &str,
    network: BitcoinCashNetwork,
) -> Result<Option<PayoutAddress>, String> {
    if bch_share::decode(typed.trim()).is_ok() {
        return Err(format!(
            "That is a share address. The payout address is a regular {}: address.",
            network.cashaddr_prefix()
        ));
    }
    read_cashaddr(typed, network).map_err(|error| match error {
        CashAddrError::PrefixMismatch | CashAddrError::UnknownPrefix => format!(
            "The payout address is for another network: this public P2Pool instance pays {}: \
             addresses.",
            network.cashaddr_prefix()
        ),
        CashAddrError::UnsupportedVersion => {
            "The payout address has a type P2Pool doesn't pay.".to_string()
        }
        error => format!(
            "The payout address doesn't read as a CashAddr: {}.",
            what_is_wrong(&error)
        ),
    })
}

/// The share address of the owner typed, `None` when nothing was: a P2PKH
/// address of the miner's wallet names its key, and a share address is taken
/// as it is.
fn share_address(
    typed: &str,
    network: BitcoinCashNetwork,
) -> Result<Option<BchShareAddress>, String> {
    let share_network = network.share_network();
    if let Ok(share) = bch_share::parse(typed.trim(), share_network) {
        return Ok(Some(share));
    }
    let owner = read_cashaddr(typed, network).map_err(|error| match error {
        CashAddrError::PrefixMismatch | CashAddrError::UnknownPrefix => format!(
            "The share owner is for another network or mistyped: on this public P2Pool instance \
             it is a {}: or {}: address.",
            network.cashaddr_prefix(),
            share_network.prefix()
        ),
        CashAddrError::UnsupportedVersion => ONLY_A_KEY_OWNS_SHARES.to_string(),
        error => format!(
            "The share owner doesn't read as a CashAddr: {}.",
            what_is_wrong(&error)
        ),
    })?;
    owner
        .map(|owner| {
            BchShareAddress::of_payout_key(&owner, share_network)
                .ok_or_else(|| ONLY_A_KEY_OWNS_SHARES.to_string())
        })
        .transpose()
}

const ONLY_A_KEY_OWNS_SHARES: &str = "Only a P2PKH address (q... or z...) can own shares. Ask \
     your wallet for a regular receiving address.";

/// The CashAddr typed, `None` when nothing was. As when the miner connects,
/// the network's prefix may be left out.
fn read_cashaddr(
    typed: &str,
    network: BitcoinCashNetwork,
) -> Result<Option<PayoutAddress>, CashAddrError> {
    let Some(typed) = given(typed.trim()) else {
        return Ok(None);
    };
    let decoded = if typed.contains(':') {
        cashaddr::decode(typed, network)
    } else if typed.bytes().any(|byte| byte.is_ascii_lowercase()) {
        cashaddr::decode(&format!("{}:{typed}", network.cashaddr_prefix()), network)
    } else {
        let lowercase = typed.to_ascii_lowercase();
        cashaddr::decode(
            &format!("{}:{lowercase}", network.cashaddr_prefix()),
            network,
        )
    };
    decoded.map(|address| Some(address.to_payout_address()))
}

fn what_is_wrong(error: &CashAddrError) -> &'static str {
    match error {
        CashAddrError::MixedCase => {
            "it mixes uppercase and lowercase, as addresses in the old format do"
        }
        CashAddrError::InvalidCharacter => "it has a character CashAddr doesn't use",
        CashAddrError::Checksum => "its checksum is wrong, so a character is mistyped",
        CashAddrError::MissingPrefix | CashAddrError::Payload => "it is not complete",
        CashAddrError::UnknownPrefix | CashAddrError::PrefixMismatch => "it is for another network",
        CashAddrError::UnsupportedVersion => "it has a type P2Pool doesn't pay",
    }
}
