// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod cashaddr;
/// The coinbase tag rules, shared with the clients that mine on a P2Pool
/// node.
pub use p2poolv2_coinbase_tag as coinbase_tag;

use bitcoin::base58;
use bitcoin::secp256k1::{Keypair, Secp256k1, SecretKey};
use bitcoin::{Address, BlockHash, Network};
use bitcoindrpc::BitcoinRpcConfig;
use p2poolv2_wallet::Address as ShareAddress;
use p2poolv2_wallet::bch_share::{self, BchShareAddress, BchShareNetwork};
pub use p2poolv2_wallet::payout_address::PayoutAddress;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::marker::PhantomData;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

/// Default version mask for BIP 323 version rolling.
pub const DEFAULT_VERSION_MASK: i32 = 0x1fffe000;

/// Stratum difficulty cap when `maximum_difficulty` is not configured: 2^32.
///
/// A session at this difficulty that submits a share every 3.33 seconds, the
/// difficulty adjuster's target, hashes at about 5.5 EH/s: more than the whole
/// Bitcoin Cash network, and a large farm behind one proxy connection on
/// Bitcoin. It stays far below either network's block difficulty, so a miner
/// never withholds a block because its share target is harder than the
/// block's. Without a cap a miner could ask for `d=18446744073709551615` and
/// drive the adjuster's sums to their limits.
pub const DEFAULT_MAXIMUM_DIFFICULTY: u64 = 1 << 32;

/// One hundred percent, in basis points.
pub const MAX_BASIS_POINTS: u16 = 10_000;

/// Donation a Bitcoin Cash node makes when `donation_address` is set and
/// `donation` is not: 100 basis points, 1%. An operator may raise it, lower
/// it, or set 0 so miners who choose nothing donate nothing. Each miner may
/// still choose their own at login (`donation=`).
///
/// The donation address is an ordinary setting, as on upstream P2Poolv2:
/// the share chain checks the rate, not the address. A node without
/// `donation_address` donates nothing.
pub const DEFAULT_BITCOIN_CASH_DONATION: u16 = 100;

/// An example Bitcoin Cash donation key, for tests and the porting vectors
/// only. Any payout address is a valid donation address; the node has no
/// built-in one.
#[cfg(any(test, feature = "test-utils"))]
pub const EXAMPLE_DONATION_PUBKEY_HASH: [u8; 20] = [
    0xb2, 0x5a, 0x2f, 0x0a, 0x68, 0x07, 0x3f, 0xad, 0x86, 0x4f, 0x68, 0x4b, 0xf2, 0x6e, 0x35, 0x0b,
    0x45, 0x26, 0x35, 0x4b,
];

/// [`EXAMPLE_DONATION_PUBKEY_HASH`] as a P2PKH payout address of `network`.
#[cfg(any(test, feature = "test-utils"))]
pub fn example_donation_address(network: BitcoinCashNetwork) -> PayoutAddress {
    use bitcoin::PubkeyHash;
    use bitcoin::hashes::Hash;
    Address::p2pkh(
        PubkeyHash::from_byte_array(EXAMPLE_DONATION_PUBKEY_HASH),
        network.legacy_network(),
    )
    .into()
}

/// [`example_donation_address`] as the CashAddr a config file writes.
#[cfg(any(test, feature = "test-utils"))]
pub fn example_donation_cashaddr(network: BitcoinCashNetwork) -> &'static str {
    match network {
        BitcoinCashNetwork::Mainnet => "bitcoincash:qze95tc2dqrnltvxfa5yhunwx5952f34fvw4g6365k",
        BitcoinCashNetwork::Chipnet | BitcoinCashNetwork::Scalenet => {
            "bchtest:qze95tc2dqrnltvxfa5yhunwx5952f34fv28vandn2"
        }
        BitcoinCashNetwork::Regtest => "bchreg:qze95tc2dqrnltvxfa5yhunwx5952f34fvsm6us7sv",
    }
}

/// Operator fee a Bitcoin Cash node takes when `fee_address` is set and `fee`
/// is not: 100 basis points, 1%, of what the donation leaves. An operator may
/// set `fee` to change it.
pub const DEFAULT_BITCOIN_CASH_FEE: u16 = 100;

/// Most each of the donation and the operator fee may take of a Bitcoin Cash
/// coinbase before the PPLNS split: 1,000 basis points, 10%, each on its
/// own. There is no combined cap. The fee is taken from what the donation
/// leaves, so at most 10% of the coinbase value too, and the two together at
/// most 19%.
///
/// The share chain enforces this on every Bitcoin Cash share. Without it a
/// node could set a 100% fee to itself and keep the whole reward of every
/// block it finds, while its shares still earn a slice of everyone else's.
pub const MAX_BITCOIN_CASH_CUT: u16 = 1_000;

/// The highest payout level `k` a Bitcoin Cash share may carry: level `k`
/// pays slices below `546 * 2^k` satoshis by a draw
/// (`docs/sharechain/small-miners-design.md`, part 4), so level 7 is 69,888
/// satoshis, the cap that keeps large amounts out of any draw. A share-chain
/// rule: a share header above it does not decode.
pub const MAX_PAYOUT_LEVEL: u8 = 7;

/// The lowest payout level `k` a Bitcoin Cash share may carry. Level 0 paid
/// 546 satoshis, which is below dust once the payout tree's fee is taken, so
/// a level 0 win that landed in the tree went to the tree's largest payee.
/// A header below it does not decode, and a `payout_level` below it is
/// refused.
pub const MIN_PAYOUT_LEVEL: u8 = 1;

/// Why `level` is not a Bitcoin Cash payout level: it is below
/// [`MIN_PAYOUT_LEVEL`]. The message names `level`, the lowest level and
/// that level's amount, `546 * 2^k` satoshis.
pub fn payout_level_below_minimum(level: u8) -> String {
    let amount = 546u64 << MIN_PAYOUT_LEVEL;
    format!(
        "payout level {level} is below the lowest payout level \
         {MIN_PAYOUT_LEVEL} ({amount} satoshis)"
    )
}

/// The payout level a Bitcoin Cash node gives a miner whose login chooses
/// none, when `payout_level` is not set: level 5, 17,472 satoshis, about
/// 0.85% of a payment spent at the default `spend_cost`. Node policy.
pub const DEFAULT_PAYOUT_LEVEL: u8 = 5;

/// What spending one payment costs, in satoshis, when `spend_cost` is not
/// set: a P2PKH input of 148 bytes at 1 sat/byte. A miner's
/// `fee-tolerance=` option is a share of a payment this cost may take.
pub const DEFAULT_SPEND_COST: u64 = 148;

/// Error type for configuration parsing and validation.
#[derive(Debug, Clone)]
pub struct ConfigError {
    pub message: String,
}

impl std::error::Error for ConfigError {}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

/// Parse a payout address for the chain this node is configured to mine.
///
/// Bitcoin keeps the existing address parser. Bitcoin Cash accepts only a
/// CashAddr whose prefix matches `bitcoin_cash_network`: P2PKH, P2SH20 or
/// P2SH32, token-aware or not. Either way the result is the script paid.
pub fn parse_payout_address(
    address: &str,
    chain: Chain,
    network: Network,
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
) -> Result<PayoutAddress, ConfigError> {
    match chain {
        Chain::Bitcoin => parse_address(address, network).map(PayoutAddress::from),
        Chain::BitcoinCash => {
            let bitcoin_cash_network = bitcoin_cash_network.ok_or_else(|| ConfigError {
                message: "bitcoin_cash_network is required when chain is bitcoin-cash".to_string(),
            })?;
            cashaddr::decode(address, bitcoin_cash_network)
                .map(|decoded| decoded.to_payout_address())
                .map_err(|error| ConfigError {
                    message: format!("Invalid Bitcoin Cash payout address: {error}"),
                })
        }
    }
}

/// Parse and validate a bitcoin address string for a given network.
pub fn parse_address(address: &str, network: Network) -> Result<Address, ConfigError> {
    let parsed_address = Address::from_str(address).map_err(|error| ConfigError {
        message: format!("Invalid address: {error}"),
    })?;

    parsed_address
        .require_network(network)
        .map_err(|_| ConfigError {
            message: format!("Address does not match network: {network}"),
        })
}

/// Parse and validate a share chain address string for a given network.
///
/// Kept separate from [`parse_address`] because the two live on different
/// chains: this one owns share coinbase outputs, that one receives bitcoin.
pub fn parse_share_address(address: &str, network: Network) -> Result<ShareAddress, ConfigError> {
    ShareAddress::from_str(address)
        .map_err(|error| ConfigError {
            message: format!("Invalid share chain address: {error}"),
        })?
        .require_network(network)
        .map_err(|error| ConfigError {
            message: format!("Invalid share chain address: {error}"),
        })
}

/// Pool operating mode.
///
/// P2Poolv2 mode runs the full share chain with ASERT difficulty and
/// P2P networking.  Hydrapool mode runs a standalone PPLNS pool where
/// the share chain ASERT difficulty is not enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum PoolMode {
    /// Full P2Poolv2 share chain mode (default)
    #[serde(alias = "P2Poolv2", alias = "p2poolv2")]
    #[default]
    P2poolv2,
    /// Standalone PPLNS pool mode
    #[serde(alias = "Hydrapool", alias = "hydrapool")]
    Hydrapool,
}

/// Block chain that supplies work templates and coinbase payout scripts.
///
/// Existing configurations omit this field and stay on Bitcoin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Chain {
    /// Bitcoin. Template requests include SegWit, and Signet when selected.
    #[default]
    Bitcoin,
    /// Bitcoin Cash. Template requests omit Bitcoin-only rules and are
    /// validated before a job is built. Payout addresses are CashAddr.
    BitcoinCash,
}

/// Bitcoin Cash network selected by the operator.
///
/// Chipnet and scalenet use the `bchtest` CashAddr prefix. BCHN uses that
/// same prefix for its other test networks, so the prefix does not
/// distinguish chipnet from scalenet, testnet3 or testnet4. The RPC URL has
/// to point at the network named here; the node checks at start that it does
/// (`node_chain_names`, `bch_only_block`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BitcoinCashNetwork {
    /// Bitcoin Cash mainnet. CashAddr prefix `bitcoincash`.
    #[serde(alias = "main")]
    Mainnet,
    /// Bitcoin Cash chipnet. CashAddr prefix `bchtest`.
    Chipnet,
    /// Bitcoin Cash regtest. CashAddr prefix `bchreg`.
    Regtest,
    /// Bitcoin Cash scalenet, BCHN's network for testing big blocks: a
    /// 256 MB block size floor, reorged back to height 10,000 now and then
    /// (BCHN `doc/test-networks.md`, `CScaleNetParams`). CashAddr prefix
    /// `bchtest`.
    Scalenet,
}

/// The `[stratum]` key that once chose the Bitcoin Cash main or mini share
/// chain. The two merged into one share chain on 2026-11-09, which keeps the
/// mini chain's anchor, ceiling and genesis, so [`Config::load`] refuses a
/// config that still sets it.
pub const REMOVED_BCH_SHARE_CHAIN_KEY: &str = "bch_share_chain";

/// The `[stratum]` key that once let a Bitcoin Cash node serve Stratum V2
/// clients, and take templates from a Template Provider, without the large
/// templates extension (`0x4C54`). The node now always requires it, as
/// CHIP-2026-12 asks of a new deployment, so the key does nothing.
/// [`Config::load`] ignores a config that still sets it instead of refusing
/// it, so the node still starts, and the node says so at start
/// ([`Config::ignored_sv2_backward_compatible`]).
pub const RETIRED_SV2_BACKWARD_COMPATIBLE_KEY: &str = "sv2_backward_compatible";

impl BitcoinCashNetwork {
    /// The network's name as `bitcoin_cash_network` spells it: "mainnet",
    /// "chipnet", "regtest" or "scalenet".
    pub fn name(self) -> &'static str {
        match self {
            BitcoinCashNetwork::Mainnet => "mainnet",
            BitcoinCashNetwork::Chipnet => "chipnet",
            BitcoinCashNetwork::Regtest => "regtest",
            BitcoinCashNetwork::Scalenet => "scalenet",
        }
    }

    /// The share-chain P2P port of this network's nodes: the port of the
    /// sample `listen_address`, the port the built-in seeds name and the
    /// virtual port of a node's onion service. Chipnet has its own, 6886, so
    /// one host can run a mainnet and a chipnet node on their defaults, as
    /// each Bitcoin Cash Node network has a default port of its own.
    pub fn default_p2p_port(self) -> u16 {
        match self {
            BitcoinCashNetwork::Chipnet => 6886,
            BitcoinCashNetwork::Mainnet
            | BitcoinCashNetwork::Regtest
            | BitcoinCashNetwork::Scalenet => 6884,
        }
    }

    /// Human-readable prefix covered by the CashAddr checksum.
    pub fn cashaddr_prefix(self) -> &'static str {
        match self {
            BitcoinCashNetwork::Mainnet => "bitcoincash",
            BitcoinCashNetwork::Chipnet | BitcoinCashNetwork::Scalenet => "bchtest",
            BitcoinCashNetwork::Regtest => "bchreg",
        }
    }

    /// Share address network (`p2pool`, `tp2pool`, `rp2pool`, `sp2pool`) for
    /// this Bitcoin Cash network.
    pub fn share_network(self) -> BchShareNetwork {
        match self {
            BitcoinCashNetwork::Mainnet => BchShareNetwork::Mainnet,
            BitcoinCashNetwork::Chipnet => BchShareNetwork::Chipnet,
            BitcoinCashNetwork::Regtest => BchShareNetwork::Regtest,
            BitcoinCashNetwork::Scalenet => BchShareNetwork::Scalenet,
        }
    }

    /// The Bitcoin Cash network a share address network belongs to.
    ///
    /// Each share address prefix (`p2pool`, `tp2pool`, `rp2pool`, `sp2pool`)
    /// names one network. Payout addresses use BCHN's prefixes, where chipnet
    /// and scalenet share `bchtest`.
    pub fn from_share_network(share_network: BchShareNetwork) -> Self {
        match share_network {
            BchShareNetwork::Mainnet => BitcoinCashNetwork::Mainnet,
            BchShareNetwork::Chipnet => BitcoinCashNetwork::Chipnet,
            BchShareNetwork::Regtest => BitcoinCashNetwork::Regtest,
            BchShareNetwork::Scalenet => BitcoinCashNetwork::Scalenet,
        }
    }

    /// Bitcoin network whose base58 version bytes and proof-of-work limit
    /// match this Bitcoin Cash network: mainnet `0x1d00ffff`, chipnet and
    /// scalenet `0x1d00ffff` (as testnet), regtest `0x207fffff`. It is the
    /// network class a decoded CashAddr payout is held under, and it is the
    /// `stratum.network` a Bitcoin Cash node uses for difficulty and its P2P
    /// protocol id.
    pub fn legacy_network(self) -> Network {
        match self {
            BitcoinCashNetwork::Mainnet => Network::Bitcoin,
            BitcoinCashNetwork::Chipnet | BitcoinCashNetwork::Scalenet => Network::Testnet,
            BitcoinCashNetwork::Regtest => Network::Regtest,
        }
    }

    /// The `chain` names Bitcoin Cash nodes' `getblockchaininfo` reports on
    /// this network: BCHN's first (`CBaseChainParams` in its
    /// `src/chainparamsbase.cpp`), then BCHD's (`Name` in its
    /// `chaincfg/params.go`). BCHD has no scalenet.
    pub fn node_chain_names(self) -> &'static [&'static str] {
        match self {
            BitcoinCashNetwork::Mainnet => &["main", "mainnet"],
            BitcoinCashNetwork::Chipnet => &["chip", "chipnet"],
            BitcoinCashNetwork::Regtest => &["regtest"],
            BitcoinCashNetwork::Scalenet => &["scale"],
        }
    }

    /// A block only Bitcoin Cash on this network has, as (height, hash): a
    /// checkpoint from BCHN's `src/chainparams.cpp`. A node whose block at
    /// that height differs follows another chain. `None` on regtest, whose
    /// blocks are local.
    ///
    /// - Mainnet: block 661,648, the first block after the November 2020
    ///   upgrade, where eCash (then Bitcoin ABC) split off. It is also after
    ///   the November 2018 split of Bitcoin SV, and Bitcoin never had it.
    /// - Chipnet: block 115,252, where chipnet forked from testnet4.
    /// - Scalenet: block 10,000, the height scalenet is reorged back to, so
    ///   it stays in the chain.
    pub fn bch_only_block(self) -> Option<(u64, &'static str)> {
        match self {
            BitcoinCashNetwork::Mainnet => Some((
                661_648,
                "0000000000000000029e471c41818d24b8b74c911071c4ef0b4a0509f9b5a8ce",
            )),
            BitcoinCashNetwork::Chipnet => Some((
                115_252,
                "00000000040ba9641ba98a37b2e5ceead38e4e2930ac8f145c8094f94c708727",
            )),
            BitcoinCashNetwork::Scalenet => Some((
                10_000,
                "00000000b711dc753130e5083888d106f99b920b1b8a492eb5ac41d40e482905",
            )),
            BitcoinCashNetwork::Regtest => None,
        }
    }

    /// A confirmed share compiled into this release for `self`, if any.
    ///
    /// Returns `None` on regtest, whose share chains are local, and on
    /// networks that do not yet have a pinned share.
    pub fn trusted_share(self) -> Result<Option<TrustedShare>, ConfigError> {
        let entry = match self {
            BitcoinCashNetwork::Mainnet => BUILTIN_TRUSTED_SHARE_MAINNET,
            BitcoinCashNetwork::Chipnet => BUILTIN_TRUSTED_SHARE_CHIPNET,
            BitcoinCashNetwork::Scalenet => BUILTIN_TRUSTED_SHARE_SCALENET,
            BitcoinCashNetwork::Regtest => None,
        };
        entry
            .map(BuiltInTrustedShare::try_to_trusted_share)
            .transpose()
    }
}

/// Maximum age of a built-in release trusted share at release time: 7 days.
pub const RELEASE_TRUSTED_SHARE_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;

/// Maximum amount a built-in trusted share timestamp may lie ahead of the
/// release clock: 2 hours.
const RELEASE_TRUSTED_SHARE_MAX_FUTURE_SECS: u64 = 2 * 60 * 60;

/// Where a trusted share came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustedShareSource {
    /// Compiled into this release for the network.
    BuiltIn,
    /// Set by the operator via `[network] trusted_share`.
    Config,
}

/// Compile-time built-in trusted share entry for a Bitcoin Cash network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltInTrustedShare {
    /// Share chain height (must be at least 1; height 0 is genesis).
    pub height: u32,
    /// Expected share block hash in standard display hex order.
    pub hash: &'static str,
    /// Share header timestamp in Unix seconds.
    pub time: u64,
    /// The store format (`STORE_FORMAT_VERSION`) of the chain the share lies
    /// on. A rule change that starts the share chain anew raises the format,
    /// and a share of the chain before it must leave the release.
    pub store_format: u32,
}

impl BuiltInTrustedShare {
    /// Convert this compile-time constant into a validated [`TrustedShare`].
    pub fn try_to_trusted_share(self) -> Result<TrustedShare, ConfigError> {
        if self.height == 0 {
            return Err(ConfigError {
                message: "built-in trusted share height must be at least 1 (height 0 is genesis)"
                    .to_string(),
            });
        }
        let hash = BlockHash::from_str(self.hash).map_err(|error| ConfigError {
            message: format!(
                "invalid built-in trusted share hash \"{}\": {error}",
                self.hash
            ),
        })?;
        Ok(TrustedShare {
            height: self.height,
            hash,
            source: TrustedShareSource::BuiltIn,
            time: Some(self.time),
        })
    }
}

/// A share height and hash a node trusts to lie on the share chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrustedShare {
    /// Share chain height (must be at least 1; height 0 is genesis).
    pub height: u32,
    /// Expected share block hash at `height`.
    pub hash: BlockHash,
    /// Whether this entry came from the release or from `[network] trusted_share`.
    pub source: TrustedShareSource,
    /// Share header timestamp in Unix seconds when known ahead of sync.
    pub time: Option<u64>,
}

impl TrustedShare {
    /// Parse an operator-supplied `"HEIGHT:HASH"` string.
    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        let (height_text, hash_text) = value.split_once(':').ok_or_else(|| ConfigError {
            message: format!("expected \"HEIGHT:HASH\", got \"{value}\""),
        })?;
        if height_text.is_empty() || !height_text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ConfigError {
                message: format!("invalid trusted share height \"{height_text}\""),
            });
        }
        let height = height_text.parse::<u32>().map_err(|error| ConfigError {
            message: format!("invalid trusted share height \"{height_text}\": {error}"),
        })?;
        if height == 0 {
            return Err(ConfigError {
                message: "trusted share height must be at least 1 (height 0 is genesis)"
                    .to_string(),
            });
        }
        let hash = BlockHash::from_str(hash_text).map_err(|error| ConfigError {
            message: format!("invalid trusted share hash \"{hash_text}\": {error}"),
        })?;
        Ok(Self {
            height,
            hash,
            source: TrustedShareSource::Config,
            time: None,
        })
    }
}

impl fmt::Display for TrustedShare {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.height, self.hash)
    }
}

/// Mainnet has not started yet (after 15 May 2027). After launch, set a
/// trusted share on day 2 or 3, refresh after two weeks, and refresh on
/// every release.
pub const BUILTIN_TRUSTED_SHARE_MAINNET: Option<BuiltInTrustedShare> = None;

/// When chipnet's share chain last started anew, in Unix seconds
/// (2027-01-01 00:00 UTC). A share can be built in once 8,640 others lie on
/// it, so the release workflow lets a release go without one for the first
/// 7 days of a chain. It reads the number from this line.
pub const CHIPNET_SHARE_CHAIN_STARTED: u64 = 1_798_761_600;

/// None while the chipnet share chain is young: it started anew at share
/// version 1, and every node would stop at a share built in from the chain
/// before it. The next release sets a share of the new chain.
pub const BUILTIN_TRUSTED_SHARE_CHIPNET: Option<BuiltInTrustedShare> = None;

/// Scalenet reorgs back to height 10,000 periodically and has no permanent
/// share chain.
pub const BUILTIN_TRUSTED_SHARE_SCALENET: Option<BuiltInTrustedShare> = None;

/// Whether a built-in trusted share timestamp is fresh enough for a release
/// cut at `now_secs` (at most 7 days old and at most 2 hours ahead of UTC).
pub fn is_trusted_share_fresh_for_release(share_time: u64, now_secs: u64) -> bool {
    share_time <= now_secs.saturating_add(RELEASE_TRUSTED_SHARE_MAX_FUTURE_SECS)
        && now_secs.saturating_sub(share_time) <= RELEASE_TRUSTED_SHARE_MAX_AGE_SECS
}

/// Combine the built-in release trusted share (when present on Bitcoin Cash)
/// with the operator-supplied `[network] trusted_share` entry.
///
/// Both apply when present. Conflicting hashes at the same height return an
/// error; identical entries at the same height keep the built-in entry so its
/// known timestamp is preserved.
pub fn resolve_trusted_shares(
    chain: Chain,
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
    configured: Option<&str>,
) -> Result<Vec<TrustedShare>, ConfigError> {
    let built_in = if chain == Chain::BitcoinCash {
        bitcoin_cash_network
            .map(BitcoinCashNetwork::trusted_share)
            .transpose()?
            .flatten()
    } else {
        None
    };
    let operator = configured.map(TrustedShare::parse).transpose()?;
    merge_trusted_shares(built_in, operator)
}

/// The built-in share and the operator's, whichever are there, by height.
fn merge_trusted_shares(
    built_in: Option<TrustedShare>,
    operator: Option<TrustedShare>,
) -> Result<Vec<TrustedShare>, ConfigError> {
    let mut resolved = Vec::with_capacity(2);
    match (built_in, operator) {
        (Some(built_in_share), Some(operator_share))
            if built_in_share.height == operator_share.height
                && built_in_share.hash != operator_share.hash =>
        {
            return Err(ConfigError {
                message: format!(
                    "trusted_share at height {} ({}) conflicts with built-in share ({})",
                    operator_share.height, operator_share.hash, built_in_share.hash
                ),
            });
        }
        (Some(built_in_share), Some(operator_share))
            if built_in_share.height == operator_share.height =>
        {
            resolved.push(built_in_share);
        }
        (Some(built_in_share), Some(operator_share)) => {
            resolved.push(built_in_share);
            resolved.push(operator_share);
        }
        (Some(built_in_share), None) => resolved.push(built_in_share),
        (None, Some(operator_share)) => resolved.push(operator_share),
        (None, None) => {}
    }
    resolved.sort_by_key(|share| share.height);
    Ok(resolved)
}

/// Marker type for raw (unparsed) StratumConfig state
#[derive(Debug, Clone, Default)]
pub struct Raw;

/// Marker type for parsed (validated) StratumConfig state
#[derive(Debug, Clone)]
pub struct Parsed;

#[derive(Debug, Clone, Deserialize)]
#[serde(bound(deserialize = "State: Default"))]
pub struct StratumConfig<State = Raw> {
    /// The hostname for the Stratum server
    pub hostname: String,
    /// The Stratum V1 port, kept only so a config that still sets it is
    /// refused with a message saying why: miners connect over Stratum V2
    /// only, on `sv2_port` (see `validate_listeners`).
    #[serde(default)]
    pub port: Option<u16>,
    /// The start difficulty for all miners that connect to the server
    pub start_difficulty: u64,
    /// The minimum difficulty for the pool
    pub minimum_difficulty: u64,
    /// The maximum difficulty for the pool. Parsing fills an unset value with
    /// [`DEFAULT_MAXIMUM_DIFFICULTY`], so a parsed config always has one.
    pub maximum_difficulty: Option<u64>,
    /// The address for solo mining payouts
    pub solo_address: Option<String>,
    /// The ZMQ publisher address for block hashes
    pub zmqpubhashblock: String,
    /// `HOST:PORT` of the node's P2P port. When set, the node's new-block
    /// announcements there wake the template task too, for nodes without ZMQ.
    /// Absent means no P2P connection to the node, as before.
    #[serde(default)]
    pub node_p2p_address: Option<String>,
    /// The bitcoin address to use for first jobs when there are no shares (string in Raw state)
    pub bootstrap_address: String,
    /// The donation address for developers (string in Raw state).
    ///
    /// Any payout address of the node's network, as on upstream P2Poolv2:
    /// peers check the donation rate, not this address. On Bitcoin it is
    /// required whenever `donation` is set. On Bitcoin Cash it is optional;
    /// without it the node donates nothing and refuses a miner's own
    /// `donation=` above 0.
    pub donation_address: Option<String>,
    /// The donation basis points.
    ///
    /// In the Raw state this is what the operator wrote. After parsing it is
    /// the node's donation: on Bitcoin Cash an unset value with
    /// `donation_address` set becomes [`DEFAULT_BITCOIN_CASH_DONATION`], and 0
    /// becomes `None` (no donation). On a Bitcoin Cash P2Pool node it is the
    /// default for miners whose login does not choose their own `donation=`,
    /// never an override of one.
    pub donation: Option<u16>,
    /// The fee address (string in Raw state). A pool operator's own cut.
    pub fee_address: Option<String>,
    /// The fee basis points, taken after the donation.
    ///
    /// On Bitcoin Cash an unset value with `fee_address` set becomes
    /// [`DEFAULT_BITCOIN_CASH_FEE`] after parsing. Bitcoin needs both fields
    /// or neither.
    pub fee: Option<u16>,
    /// Share chain address owning every share this pool mines (string in Raw
    /// state). When set, miners need not send `p2p=` in the user identity,
    /// and one that disagrees with this address is rejected at authorize.
    /// P2Poolv2 mode only; Hydrapool builds no share commitment.
    pub miner_address: Option<String>,
    /// The network can be "main", "testnet4" or "signet".
    /// On Bitcoin this is also the share-address prefix, and [`Config::load`]
    /// requires it. On Bitcoin Cash it is ignored and may be left out:
    /// [`Config::load`] and [`StratumConfig::parse`] replace it with
    /// [`StratumConfig::effective_network`], derived from
    /// `bitcoin_cash_network`.
    #[serde(
        default = "default_unset_network",
        deserialize_with = "deserialize_network"
    )]
    pub network: bitcoin::Network,
    /// Block chain that supplies work templates and payout scripts.
    /// Defaults to Bitcoin so existing configurations keep their behavior.
    #[serde(default)]
    pub chain: Chain,
    /// Required when `chain` is `bitcoin-cash`. Accepted values are
    /// `mainnet` (alias `main`), `chipnet`, and `regtest`.
    #[serde(default)]
    pub bitcoin_cash_network: Option<BitcoinCashNetwork>,
    /// Stratum V2 listen port. Required on Bitcoin Cash, where Stratum V1 is
    /// the optional one. On Bitcoin, absent means the node does not open an
    /// SV2 socket.
    #[serde(default)]
    pub sv2_port: Option<u16>,
    /// Stratum V2 authority public key, in the Stratum V2 reference
    /// implementation's text form (Base58Check of version `[1, 0]` and the
    /// 32-byte x-only key). With `sv2_authority_secret_key`, every SV2
    /// connection must complete the Noise NX handshake before any message.
    /// The keys come from an external tool; this node never generates one.
    #[serde(default)]
    pub sv2_authority_public_key: Option<String>,
    /// Stratum V2 authority secret key (Base58Check of the 32 bytes). Prefer
    /// `P2POOL_STRATUM__SV2_AUTHORITY_SECRET_KEY` over the file.
    #[serde(default)]
    pub sv2_authority_secret_key: Option<String>,
    /// Seconds a Noise certificate signed by the authority key stays valid.
    /// Defaults to [`DEFAULT_SV2_CERT_VALIDITY_SECS`].
    #[serde(default)]
    pub sv2_cert_validity_secs: Option<u64>,
    /// Whether a Stratum V2 Job Declaration connection may use Coinbase-Only
    /// mode, in which the node never sees the job's transactions. The
    /// Bitcoin Cash share chain pays nothing for a share whose found block
    /// never reaches the chain later blocks build on (`found-block-on-chain`),
    /// so a declarator gains nothing by withholding a block or making it
    /// invalid, and every client may use the mode. `false` refuses it from
    /// every client, which then gets `SetupConnection.Error`
    /// `unsupported-feature-flags` naming the `DECLARE_TX_DATA` flag it must
    /// set. Full-Template declarations, whose blocks the node checks, are
    /// always taken. Out-of-band transactions held by the node are not in
    /// Coinbase-Only blocks; Full-Template clients need the out-of-band
    /// service on their side. A node without that rule, on Bitcoin or in
    /// Hydrapool mode, refuses Coinbase-Only whatever this says.
    #[serde(default = "default_sv2_coinbase_only")]
    pub sv2_coinbase_only: bool,
    /// Where block templates come from. `rpc`, the default and what every
    /// existing configuration uses, asks the node in `[bitcoinrpc]`.
    /// `rpc_light` asks the same node for light templates, which leave the
    /// transactions in the node, and for full ones when it has none. `sv2`
    /// takes them from a Stratum V2 Template Provider at
    /// `template_provider_address` and sends found blocks back to it.
    #[serde(default)]
    pub template_source: TemplateSource,
    /// `HOST:PORT` of the Stratum V2 Template Provider. Needs
    /// `template_source = "sv2"`.
    #[serde(default)]
    pub template_provider_address: Option<String>,
    /// The Template Provider's authority public key, in the text form of
    /// `sv2_authority_public_key`. With it the connection runs the Noise NX
    /// handshake and accepts only a certificate this key signed. Required
    /// unless the provider listens on this computer (a loopback address).
    #[serde(default)]
    pub template_provider_authority_public_key: Option<String>,
    /// `HOST:PORT` of a SOCKS5 proxy the Template Provider is reached
    /// through: Tor's SOCKS port for a `.onion` address, an I2P router's
    /// SOCKS proxy for a `.i2p` address. The provider's name goes to the
    /// proxy and is never resolved on this computer. Needs
    /// `template_provider_authority_public_key`.
    #[serde(default)]
    pub template_provider_proxy: Option<String>,
    /// The version mask to use for version-rolling
    #[serde(deserialize_with = "deserialize_version_mask")]
    pub version_mask: i32,
    /// Test config to ignore difficulty
    pub ignore_difficulty: Option<bool>,
    /// The operator line of the coinbase tag (`docs/stratum.md`, "The
    /// coinbase tag"), cut to what the node line and the chain line leave,
    /// at least [`coinbase_tag::MIN_OPERATOR_ROOM`] characters, and left out
    /// when it breaks the coinbase name rules
    /// ([`coinbase_tag::fit_coinbase_tag`]). Unset, empty or `P2Poolv2`
    /// (the old default) names no operator, and a Bitcoin Cash node then
    /// writes the name it generated on its first start and kept in
    /// [`NetworkConfig::operator_name_file`], so the tag keeps the same
    /// operator across restarts until this setting names one. `Unknown` is
    /// written as [`coinbase_tag::UNKNOWN_OPERATOR`] and generates no name.
    pub pool_signature: Option<String>,
    /// Written after a space at the end of the node line of the coinbase tag,
    /// after the node software and version the node reports. Cut to
    /// [`coinbase_tag::MAX_NODE_LABEL_LENGTH`] characters and left out when
    /// it breaks the coinbase name rules.
    #[serde(default)]
    pub node_label: Option<String>,
    /// Maximum concurrent stratum connections. Default: 90% of OS fd limit.
    pub max_connections: Option<u32>,
    /// The Stratum V1 over TLS port and its certificate and key, kept only
    /// so a config that still sets them is refused with a message saying
    /// why (see `validate_listeners`). Stratum V2 encrypts with its Noise
    /// handshake instead.
    pub tls_port: Option<u16>,
    /// See [`Self::tls_port`].
    pub tls_cert_path: Option<String>,
    /// See [`Self::tls_port`].
    pub tls_key_path: Option<String>,
    /// Wait for the share chain to be current before accepting stratum
    /// connections. Set to false when bootstrapping a new network.
    #[serde(default = "default_wait_for_chain_sync")]
    pub wait_for_chain_sync: bool,
    /// Pool operating mode. Defaults to P2Poolv2 when not specified.
    #[serde(default)]
    pub mode: PoolMode,
    /// A JSON file listing the tokens a Bitcoin Cash P2Pool node
    /// merge-mines for its miners (`docs/bch-auxpow.md`, "Merge-mining
    /// tokens on a public node"). Every miner's jobs then carry a root of
    /// their own token leaves at output 0, with their P2Pool donation and
    /// the node's fee as per-win cuts. The node reads it again whenever it
    /// changes, so the tool that claims a token can move its state. Unset,
    /// the node merge-mines nothing. Bitcoin Cash in P2Pool mode only.
    #[serde(default)]
    pub merge_mining_tokens: Option<String>,
    /// The payout level, [`MIN_PAYOUT_LEVEL`] to [`MAX_PAYOUT_LEVEL`], a
    /// Bitcoin Cash node gives a miner whose login sets neither
    /// `min-payout=` nor `fee-tolerance=`. Parsing fills an unset value with
    /// [`DEFAULT_PAYOUT_LEVEL`] and refuses one below the lowest or above
    /// the maximum.
    #[serde(default)]
    pub payout_level: Option<u8>,
    /// What spending one payment costs, in satoshis, for a miner's
    /// `fee-tolerance=` option and the node's level policy. Parsing fills an
    /// unset value with [`DEFAULT_SPEND_COST`].
    #[serde(default)]
    pub spend_cost: Option<u64>,

    // Parsed addresses - only available when State = Parsed
    #[serde(skip)]
    pub bootstrap_address_parsed: Option<PayoutAddress>,
    #[serde(skip)]
    pub donation_address_parsed: Option<PayoutAddress>,
    /// The address a miner's own `donation=` pays: the configured
    /// `donation_address` on a Bitcoin Cash node, even when the node's own
    /// `donation` is 0. `None` on Bitcoin and without `donation_address`.
    #[serde(skip)]
    pub miner_donation_address_parsed: Option<PayoutAddress>,
    /// A Bitcoin Cash `donation` above 0 set without `donation_address`.
    /// The node donates nothing and says so at start; `None` otherwise.
    #[serde(skip)]
    pub ignored_donation: Option<u16>,
    #[serde(skip)]
    pub fee_address_parsed: Option<PayoutAddress>,
    #[serde(skip)]
    pub miner_address_parsed: Option<ShareAddress>,
    /// Bitcoin Cash share owner, set only when `chain` is bitcoin-cash.
    #[serde(skip)]
    pub bch_miner_address: Option<BchShareAddress>,
    /// Decoded Stratum V2 authority keys, when both are configured.
    #[serde(skip)]
    pub sv2_authority: Option<Sv2Authority>,
    /// The checked Template Provider, set when `template_source` is `sv2`.
    #[serde(skip)]
    pub template_provider: Option<TemplateProvider>,

    #[serde(skip)]
    #[serde(default)]
    _state: PhantomData<State>,
}

impl<State> StratumConfig<State> {
    /// The network difficulty, P2P protocol id, and payout parsing use.
    ///
    /// Bitcoin uses `network` as configured. Bitcoin Cash uses the network
    /// implied by `bitcoin_cash_network`, whatever `network` says, so every
    /// node on one Bitcoin Cash network computes the same difficulty and
    /// speaks the same protocol id. Without `bitcoin_cash_network`, `network`
    /// is returned and parsing rejects the configuration.
    pub fn effective_network(&self) -> Network {
        match (self.chain, self.bitcoin_cash_network) {
            (Chain::BitcoinCash, Some(bitcoin_cash_network)) => {
                bitcoin_cash_network.legacy_network()
            }
            (Chain::Bitcoin, _) | (Chain::BitcoinCash, None) => self.network,
        }
    }
}

impl StratumConfig<Raw> {
    /// Parse and validate addresses, converting from Raw to Parsed state.
    ///
    /// On Bitcoin Cash the parsed `network` is [`Self::effective_network`].
    pub fn parse(mut self) -> Result<StratumConfig<Parsed>, ConfigError> {
        self.network = self.effective_network();

        validate_listeners(
            self.port,
            self.tls_port,
            self.tls_cert_path.is_some() || self.tls_key_path.is_some(),
            self.sv2_port,
        )?;

        // A Bitcoin Cash donation_address alone takes the default donation,
        // and a donation with nowhere to pay it is ignored with a warning
        // (`resolve_donation`). Bitcoin keeps upstream's both-or-neither rule.
        if self.chain == Chain::Bitcoin
            && self.donation_address.is_some() != self.donation.is_some()
        {
            return Err(ConfigError {
                message: "donation_address and donation must both be set or both be unset"
                    .to_string(),
            });
        }

        // A Bitcoin Cash fee_address alone takes the default fee; a fee with
        // nowhere to pay it is an error on both chains.
        let fee_needs_address = self.fee.is_some() && self.fee_address.is_none();
        let address_needs_fee =
            self.chain == Chain::Bitcoin && self.fee_address.is_some() && self.fee.is_none();
        if fee_needs_address || address_needs_fee {
            return Err(ConfigError {
                message: "fee_address and fee must both be set or both be unset".to_string(),
            });
        }

        // This node runs the share chain only. Hydrapool, upstream's
        // standalone pool mode, is refused on every chain: its code stays as
        // upstream has it, but no configuration can turn it on.
        if self.mode == PoolMode::Hydrapool {
            return Err(ConfigError {
                message: "mode hydrapool is not available; this node runs the share \
                          chain only (mode p2poolv2)"
                    .to_string(),
            });
        }

        // Hydrapool never builds a share commitment, so a share chain address
        // could not be used there. Fail at startup rather than let an operator
        // believe their shares are being assigned to it.
        if self.miner_address.is_some() && self.mode == PoolMode::Hydrapool {
            return Err(ConfigError {
                message:
                    "miner_address cannot be set when mode is hydrapool, which has no share chain"
                        .to_string(),
            });
        }

        match (self.chain, self.bitcoin_cash_network) {
            (Chain::Bitcoin, Some(_)) => {
                return Err(ConfigError {
                    message: "bitcoin_cash_network is only valid when chain is bitcoin-cash"
                        .to_string(),
                });
            }
            (Chain::BitcoinCash, None) => {
                return Err(ConfigError {
                    message: "bitcoin_cash_network is required when chain is bitcoin-cash"
                        .to_string(),
                });
            }
            (Chain::Bitcoin, None) | (Chain::BitcoinCash, Some(_)) => {}
        }

        // Tokens are merge-mined through the Bitcoin Cash coinbase P2Pool
        // builds for each miner; Bitcoin and Hydrapool build none.
        if self.merge_mining_tokens.is_some()
            && (self.chain != Chain::BitcoinCash || self.mode != PoolMode::P2poolv2)
        {
            return Err(ConfigError {
                message: "merge_mining_tokens needs chain = bitcoin-cash in p2poolv2 mode"
                    .to_string(),
            });
        }

        if self.chain == Chain::BitcoinCash
            && let Some(solo_address) = &self.solo_address
        {
            parse_payout_address(
                solo_address,
                self.chain,
                self.network,
                self.bitcoin_cash_network,
            )?;
        }

        // Bitcoin share addresses use this network's bech32m prefix. Bitcoin
        // Cash share addresses use bitcoin_cash_network, so that chain does
        // not have to name a Bitcoin share prefix. Genesis still reads network.
        if self.mode == PoolMode::P2poolv2 && self.chain == Chain::Bitcoin {
            p2poolv2_wallet::expected_hrp(self.network).map_err(|error| ConfigError {
                message: format!(
                    "Network {} cannot be used for a share chain: {error}",
                    self.network
                ),
            })?;
        }

        let bootstrap_address_parsed = parse_payout_address(
            &self.bootstrap_address,
            self.chain,
            self.network,
            self.bitcoin_cash_network,
        )?;

        let (miner_address_parsed, bch_miner_address) = match self.chain {
            Chain::Bitcoin => (
                self.miner_address
                    .as_ref()
                    .map(|address| parse_share_address(address, self.network))
                    .transpose()?,
                None,
            ),
            Chain::BitcoinCash => {
                let bitcoin_cash_network =
                    self.bitcoin_cash_network.ok_or_else(|| ConfigError {
                        message: "bitcoin_cash_network is required when chain is bitcoin-cash"
                            .to_string(),
                    })?;
                let parsed = self
                    .miner_address
                    .as_ref()
                    .map(|address| bch_share::parse(address, bitcoin_cash_network.share_network()))
                    .transpose()
                    .map_err(|error| ConfigError {
                        message: format!("Invalid Bitcoin Cash share address: {error}"),
                    })?;
                (None, parsed)
            }
        };

        let ResolvedDonation {
            address: donation_address_parsed,
            basis_points: donation,
            miner_address: miner_donation_address_parsed,
            ignored_basis_points: ignored_donation,
        } = resolve_donation(
            self.chain,
            self.network,
            self.bitcoin_cash_network,
            self.donation_address.as_deref(),
            self.donation,
        )?;

        let fee_address_parsed = self
            .fee_address
            .as_ref()
            .map(|addr| {
                parse_payout_address(addr, self.chain, self.network, self.bitcoin_cash_network)
            })
            .transpose()?;

        let fee = match (self.chain, &self.fee_address, self.fee) {
            (Chain::BitcoinCash, Some(_), None) => Some(DEFAULT_BITCOIN_CASH_FEE),
            (_, _, fee) => fee,
        };

        // An ignored donation is still held to the cap: a rate no node
        // could pay is a typo, not a setting to keep.
        validate_cuts(self.chain, donation.or(ignored_donation), fee)?;
        validate_light_templates(self.chain, self.template_source)?;
        let payout_level = self.payout_level.unwrap_or(DEFAULT_PAYOUT_LEVEL);
        if payout_level < MIN_PAYOUT_LEVEL {
            return Err(ConfigError {
                message: payout_level_below_minimum(payout_level),
            });
        }
        if payout_level > MAX_PAYOUT_LEVEL {
            return Err(ConfigError {
                message: format!(
                    "payout_level {payout_level} is above the highest payout level, \
                     {MAX_PAYOUT_LEVEL}"
                ),
            });
        }

        let sv2_authority = parse_sv2_authority(
            self.sv2_authority_public_key.as_deref(),
            self.sv2_authority_secret_key.as_deref(),
            self.sv2_cert_validity_secs,
        )?;
        let template_provider = parse_template_provider(
            self.chain,
            self.bitcoin_cash_network,
            self.template_source,
            self.template_provider_address.as_deref(),
            self.template_provider_authority_public_key.as_deref(),
            self.template_provider_proxy.as_deref(),
        )?;

        Ok(StratumConfig {
            hostname: self.hostname,
            port: self.port,
            start_difficulty: self.start_difficulty,
            minimum_difficulty: self.minimum_difficulty,
            maximum_difficulty: Some(
                self.maximum_difficulty
                    .unwrap_or(DEFAULT_MAXIMUM_DIFFICULTY),
            ),
            solo_address: self.solo_address,
            zmqpubhashblock: self.zmqpubhashblock,
            node_p2p_address: self.node_p2p_address,
            bootstrap_address: self.bootstrap_address,
            donation_address: self.donation_address,
            donation,
            fee_address: self.fee_address,
            fee,
            miner_address: self.miner_address,
            network: self.network,
            chain: self.chain,
            bitcoin_cash_network: self.bitcoin_cash_network,
            sv2_port: self.sv2_port,
            sv2_authority_public_key: self.sv2_authority_public_key,
            sv2_authority_secret_key: self.sv2_authority_secret_key,
            sv2_cert_validity_secs: self.sv2_cert_validity_secs,
            sv2_coinbase_only: self.sv2_coinbase_only,
            template_source: self.template_source,
            template_provider_address: self.template_provider_address,
            template_provider_authority_public_key: self.template_provider_authority_public_key,
            template_provider_proxy: self.template_provider_proxy,
            version_mask: self.version_mask,
            ignore_difficulty: self.ignore_difficulty,
            pool_signature: self.pool_signature,
            node_label: self.node_label,
            max_connections: self.max_connections,
            tls_port: self.tls_port,
            tls_cert_path: self.tls_cert_path,
            tls_key_path: self.tls_key_path,
            wait_for_chain_sync: self.wait_for_chain_sync,
            mode: self.mode,
            merge_mining_tokens: self.merge_mining_tokens,
            payout_level: Some(payout_level),
            spend_cost: Some(self.spend_cost.unwrap_or(DEFAULT_SPEND_COST)),
            bootstrap_address_parsed: Some(bootstrap_address_parsed),
            donation_address_parsed,
            miner_donation_address_parsed,
            ignored_donation,
            fee_address_parsed,
            miner_address_parsed,
            bch_miner_address,
            sv2_authority,
            template_provider,
            _state: PhantomData,
        })
    }
}

impl StratumConfig<Parsed> {
    /// Get the parsed and validated bootstrap address
    pub fn bootstrap_address(&self) -> &PayoutAddress {
        self.bootstrap_address_parsed
            .as_ref()
            .expect("bootstrap_address_parsed should always be Some in Parsed state")
    }

    /// Get the parsed and validated donation address, if any
    pub fn donation_address(&self) -> Option<&PayoutAddress> {
        self.donation_address_parsed.as_ref()
    }

    /// The address a miner's own `donation=` pays, if the node has one: its
    /// configured `donation_address` on Bitcoin Cash, whatever its own rate.
    pub fn miner_donation_address(&self) -> Option<&PayoutAddress> {
        self.miner_donation_address_parsed.as_ref()
    }

    /// Get the parsed and validated fee address, if any
    pub fn fee_address(&self) -> Option<&PayoutAddress> {
        self.fee_address_parsed.as_ref()
    }

    /// Get the pool wide share chain address, if the operator configured one.
    ///
    /// When present every share this pool mines is owned by this address, and a
    /// miner supplying a different one in `p2p=` is rejected at authorize.
    pub fn miner_address(&self) -> Option<ShareAddress> {
        self.miner_address_parsed
    }

    /// Bitcoin Cash share address configured for this pool, if any.
    pub fn bch_miner_address(&self) -> Option<BchShareAddress> {
        self.bch_miner_address
    }

    /// The names the coinbase tag is fitted from
    /// ([`coinbase_tag::fit_coinbase_tag`]): `pool_signature`, `node_label`,
    /// and `subversion`, the one the node reports.
    pub fn coinbase_tag_names<'a>(
        &'a self,
        subversion: Option<&'a str>,
    ) -> coinbase_tag::TagNames<'a> {
        coinbase_tag::TagNames {
            operator: self.pool_signature.as_deref(),
            subversion,
            node_label: self.node_label.as_deref(),
        }
    }

    /// The payout level of a miner whose login chooses none
    /// ([`DEFAULT_PAYOUT_LEVEL`] unless `payout_level` is set).
    pub fn payout_level(&self) -> u8 {
        self.payout_level.unwrap_or(DEFAULT_PAYOUT_LEVEL)
    }

    /// What spending one payment costs, in satoshis
    /// ([`DEFAULT_SPEND_COST`] unless `spend_cost` is set).
    pub fn spend_cost(&self) -> u64 {
        self.spend_cost.unwrap_or(DEFAULT_SPEND_COST)
    }

    /// Stratum V2 authority keys, when the operator configured them.
    pub fn sv2_authority(&self) -> Option<Sv2Authority> {
        self.sv2_authority
    }

    /// The Stratum V2 Template Provider templates come from, when
    /// `template_source` is `sv2`. `None` means templates come over RPC.
    pub fn template_provider(&self) -> Option<&TemplateProvider> {
        self.template_provider.as_ref()
    }
}

/// Where the node gets its block templates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum TemplateSource {
    /// `getblocktemplate` from the node in `[bitcoinrpc]`.
    #[default]
    Rpc,
    /// `getblocktemplatelight` from the node in `[bitcoinrpc]`, and
    /// `submitblocklight` for a block found on one; `getblocktemplate` for
    /// any template the node cannot give light. Bitcoin Cash only.
    #[serde(rename = "rpc_light")]
    RpcLight,
    /// A Stratum V2 Template Provider, over the Template Distribution
    /// Protocol.
    Sv2,
}

/// A checked Stratum V2 Template Provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateProvider {
    /// `HOST:PORT` to connect to.
    pub address: String,
    /// The provider's 32-byte x-only authority key, pinned for the Noise
    /// handshake. `None` only for a provider on a loopback address, which
    /// is then spoken to without encryption.
    pub authority_public_key: Option<[u8; 32]>,
    /// The Bitcoin Cash network its templates must be for.
    pub network: BitcoinCashNetwork,
    /// `HOST:PORT` of the SOCKS5 proxy every connection to the provider is
    /// opened through, a redirected one included. `None` connects directly.
    pub proxy: Option<String>,
}

impl TemplateProvider {
    /// The provider a `Reconnect` from this one names: `host` and `port`,
    /// or this provider's own when `host` is empty or `port` is 0.
    ///
    /// The pinned key, the network and the proxy carry over, so a provider
    /// spoken to without encryption may only redirect to this computer, and
    /// one reached through a proxy never redirects the node to a direct
    /// connection. Without a proxy, a Tor or I2P name cannot be reached.
    pub fn redirected(&self, host: &str, port: u16) -> Result<TemplateProvider, ConfigError> {
        let (current_host, current_port) = self
            .address
            .rsplit_once(':')
            .and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)))
            .ok_or_else(|| ConfigError {
                message: format!(
                    "template provider address {} is not HOST:PORT",
                    self.address
                ),
            })?;
        let host = if host.is_empty() { current_host } else { host };
        let port = if port == 0 { current_port } else { port };
        if self.authority_public_key.is_none() && !is_loopback_host(host) {
            return Err(ConfigError {
                message: format!(
                    "an unencrypted Template Provider may not redirect to another computer ({host})"
                ),
            });
        }
        if self.proxy.is_none() && is_overlay_host(host) {
            return Err(ConfigError {
                message: format!(
                    "a Template Provider reached without a proxy may not redirect to {host}"
                ),
            });
        }
        let address = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        Ok(TemplateProvider {
            address,
            authority_public_key: self.authority_public_key,
            network: self.network,
            proxy: self.proxy.clone(),
        })
    }
}

/// Check that `template_source = "rpc_light"` is on Bitcoin Cash, whose
/// nodes are the ones with light templates.
fn validate_light_templates(chain: Chain, source: TemplateSource) -> Result<(), ConfigError> {
    if source == TemplateSource::RpcLight && chain != Chain::BitcoinCash {
        return Err(ConfigError {
            message:
                "template_source = \"rpc_light\" is supported only with chain = \"bitcoin-cash\""
                    .to_string(),
        });
    }
    Ok(())
}

/// Check the Template Provider settings against `template_source`.
///
/// `rpc` and `rpc_light` take no provider settings, so a provider address
/// left in a configuration cannot be silently ignored. `sv2` needs an
/// address, works only on Bitcoin Cash (a Bitcoin provider's required segwit
/// commitment output is not mapped), and needs the provider's key unless it
/// is on this computer: the specification allows unencrypted frames only
/// between local roles, and an unauthenticated provider could keep every
/// found block.
///
/// `proxy` is a SOCKS5 proxy the provider is reached through. It always
/// needs the provider's key: the proxy, and a Tor exit behind it, carry the
/// connection. A `.onion` or `.i2p` address needs a proxy, since nothing
/// else can reach it and the name must not go to this computer's resolver.
fn parse_template_provider(
    chain: Chain,
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
    source: TemplateSource,
    address: Option<&str>,
    authority_public_key: Option<&str>,
    proxy: Option<&str>,
) -> Result<Option<TemplateProvider>, ConfigError> {
    if source != TemplateSource::Sv2 {
        if address.is_some() || authority_public_key.is_some() || proxy.is_some() {
            return Err(ConfigError {
                message: "template_provider_address, template_provider_authority_public_key and template_provider_proxy need template_source = \"sv2\"".to_string(),
            });
        }
        return Ok(None);
    }
    let network = match (chain, bitcoin_cash_network) {
        (Chain::BitcoinCash, Some(network)) => network,
        _ => {
            return Err(ConfigError {
                message:
                    "template_source = \"sv2\" is supported only with chain = \"bitcoin-cash\""
                        .to_string(),
            });
        }
    };
    let address = address.ok_or_else(|| ConfigError {
        message: "template_source = \"sv2\" needs template_provider_address".to_string(),
    })?;
    let host = address
        .rsplit_once(':')
        .filter(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
        .map(|(host, _)| host)
        .ok_or_else(|| ConfigError {
            message: format!("template_provider_address must be HOST:PORT, got {address}"),
        })?;
    let authority_public_key = authority_public_key
        .map(|text| decode_sv2_public_key(text, "template_provider_authority_public_key"))
        .transpose()?;
    if authority_public_key.is_none() && !is_loopback_host(host) {
        return Err(ConfigError {
            message: format!(
                "template_provider_authority_public_key is required for a Template Provider on another computer ({address})"
            ),
        });
    }
    match proxy {
        Some(proxy) => {
            if !is_host_port(proxy) {
                return Err(ConfigError {
                    message: format!("template_provider_proxy must be HOST:PORT, got {proxy}"),
                });
            }
            if authority_public_key.is_none() {
                return Err(ConfigError {
                    message: format!(
                        "template_provider_authority_public_key is required for a Template Provider reached through a proxy ({proxy})"
                    ),
                });
            }
        }
        None if is_overlay_host(host) => {
            return Err(ConfigError {
                message: format!(
                    "template_provider_proxy is required for a Tor or I2P Template Provider ({address})"
                ),
            });
        }
        None => (),
    }
    Ok(Some(TemplateProvider {
        address: address.to_string(),
        authority_public_key,
        network,
        proxy: proxy.map(str::to_string),
    }))
}

/// Whether `address` is `HOST:PORT` with a host and a port number.
fn is_host_port(address: &str) -> bool {
    address
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
}

/// Whether `host` is a Tor or I2P name, which only a proxy of that network
/// can reach.
fn is_overlay_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host.ends_with(".onion") || host.ends_with(".i2p")
}

/// Whether `host` names this computer: `localhost` or a loopback IP,
/// bracketed or not.
fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Decode a Stratum V2 public key in the reference implementation's text
/// form: Base58Check of version `[1, 0]` and the 32-byte x-only key.
/// `field` names the setting in the error. The SV2 CPU miner in
/// p2poolv2_tools reads the pool's key with it too.
pub fn decode_sv2_public_key(text: &str, field: &str) -> Result<[u8; 32], ConfigError> {
    let bytes = base58::decode_check(text).map_err(|error| ConfigError {
        message: format!("Invalid {field}: {error}"),
    })?;
    match bytes.split_first_chunk::<2>() {
        Some((version, key)) if *version == SV2_PUBLIC_KEY_VERSION => {
            key.try_into().map_err(|_| ConfigError {
                message: format!("Invalid {field}: expected version 1 and a 32-byte key"),
            })
        }
        _ => Err(ConfigError {
            message: format!("Invalid {field}: expected version 1 and a 32-byte key"),
        }),
    }
}

/// Seconds a Noise certificate signed by the Stratum V2 authority key stays
/// valid when `sv2_cert_validity_secs` is not set.
pub const DEFAULT_SV2_CERT_VALIDITY_SECS: u64 = 3600;

/// Version prefix of a Stratum V2 authority public key in the reference
/// implementation's text form: little-endian `1`.
const SV2_PUBLIC_KEY_VERSION: [u8; 2] = [1, 0];

/// Stratum V2 authority keys that sign the Noise certificate.
///
/// Debug output never shows the secret.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Sv2Authority {
    /// 32-byte x-only public key miners pin.
    pub public_key: [u8; 32],
    /// 32-byte secret key.
    pub secret_key: [u8; 32],
    /// Seconds each Noise certificate stays valid.
    pub cert_validity_secs: u64,
}

impl std::fmt::Debug for Sv2Authority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sv2Authority")
            .field("public_key", &self.public_key)
            .field("secret_key", &"<redacted>")
            .field("cert_validity_secs", &self.cert_validity_secs)
            .finish()
    }
}

/// Miners connect over Stratum V2 only, on every chain and network, so a
/// node needs `sv2_port` and refuses the Stratum V1 settings: `port`, and
/// `tls_port`, `tls_cert_path` and `tls_key_path` for Stratum V1 over TLS.
///
/// Stratum V1 is plain JSON over TCP: anyone on the path can read a miner's
/// login and change its work. Stratum V2 encrypts with its Noise handshake
/// and carries the share chain's own extensions, so a node speaking both
/// would keep a second, weaker way in to defend and test. A device that
/// speaks only Stratum V1 mines through a Stratum V2 translator on the
/// miner's side, such as Pickaxe. The node's Stratum V1 code is built only
/// with the `stratum-v1` feature of `p2poolv2_lib`, which no shipped build
/// enables, and even then this check keeps its listeners off.
fn validate_listeners(
    port: Option<u16>,
    tls_port: Option<u16>,
    tls_certificate_set: bool,
    sv2_port: Option<u16>,
) -> Result<(), ConfigError> {
    if port.is_some() {
        return Err(ConfigError {
            message: "port (Stratum V1) is not supported: miners connect over Stratum V2 only, \
                      on sv2_port. Remove port; a Stratum V1 device mines through a Stratum V2 \
                      translator such as Pickaxe"
                .to_string(),
        });
    }
    if tls_port.is_some() || tls_certificate_set {
        return Err(ConfigError {
            message: "tls_port, tls_cert_path and tls_key_path (Stratum V1 over TLS) are not \
                      supported: miners connect over Stratum V2 only, which encrypts with its \
                      Noise handshake (sv2_authority_public_key and sv2_authority_secret_key). \
                      Remove them"
                .to_string(),
        });
    }
    if sv2_port.is_none() {
        return Err(ConfigError {
            message: "sv2_port is required: miners connect over Stratum V2".to_string(),
        });
    }
    Ok(())
}

/// Decode the configured Stratum V2 authority keys, if any.
///
/// Both keys or neither, and the public key must be
/// the one the secret key derives, so a typo cannot make every miner's
/// handshake fail against a key the operator did not mean to publish.
fn parse_sv2_authority(
    public_key: Option<&str>,
    secret_key: Option<&str>,
    cert_validity_secs: Option<u64>,
) -> Result<Option<Sv2Authority>, ConfigError> {
    let (public_text, secret_text) = match (public_key, secret_key) {
        (None, None) => return Ok(None),
        (Some(public_text), Some(secret_text)) => (public_text, secret_text),
        _ => {
            return Err(ConfigError {
                message: "sv2_authority_public_key and sv2_authority_secret_key must both be set or both be unset".to_string(),
            });
        }
    };
    let public_key = decode_sv2_public_key(public_text, "sv2_authority_public_key")?;
    let secret_bytes = base58::decode_check(secret_text).map_err(|_| ConfigError {
        message: "Invalid sv2_authority_secret_key: not Base58Check".to_string(),
    })?;
    let secret = SecretKey::from_slice(&secret_bytes).map_err(|_| ConfigError {
        message: "Invalid sv2_authority_secret_key: not a 32-byte secp256k1 secret key".to_string(),
    })?;
    let derived = Keypair::from_secret_key(&Secp256k1::signing_only(), &secret)
        .x_only_public_key()
        .0
        .serialize();
    if derived != public_key {
        return Err(ConfigError {
            message: "sv2_authority_public_key is not the key sv2_authority_secret_key derives"
                .to_string(),
        });
    }
    // The certificate stores its validity window in 32-bit seconds; a longer
    // value would wrap, and 0 would expire every certificate as it is issued.
    let cert_validity_secs = cert_validity_secs.unwrap_or(DEFAULT_SV2_CERT_VALIDITY_SECS);
    if cert_validity_secs == 0 || cert_validity_secs > u64::from(u32::MAX) {
        return Err(ConfigError {
            message: format!(
                "sv2_cert_validity_secs must be between 1 and {}, got {cert_validity_secs}",
                u32::MAX
            ),
        });
    }
    Ok(Some(Sv2Authority {
        public_key: derived,
        secret_key: secret.secret_bytes(),
        cert_validity_secs,
    }))
}

/// The donation this node puts in the shares it mines, and the address a
/// miner's own `donation=` pays.
#[derive(Debug, Default)]
struct ResolvedDonation {
    /// The address the node's own donation pays; `None` when it donates
    /// nothing.
    address: Option<PayoutAddress>,
    /// The node's donation in basis points; `None` when it donates nothing.
    basis_points: Option<u16>,
    /// The address a miner's `donation=` pays; `None` refuses a miner's
    /// donation above 0.
    miner_address: Option<PayoutAddress>,
    /// A Bitcoin Cash `donation` above 0 set without `donation_address`,
    /// which the node ignores.
    ignored_basis_points: Option<u16>,
}

/// Works out [`ResolvedDonation`] from the `donation_address` and `donation`
/// settings.
///
/// Bitcoin keeps the upstream rule: both fields or neither, any address, and
/// no miner choice. On Bitcoin Cash `donation_address` is any payout address
/// of the network, as on upstream P2Poolv2: `donation` defaults to
/// [`DEFAULT_BITCOIN_CASH_DONATION`] once the address is set, 0 leaves the
/// node donating nothing while miners may still choose to, and a donation
/// above 0 without an address is an error.
fn resolve_donation(
    chain: Chain,
    network: Network,
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
    donation_address: Option<&str>,
    donation: Option<u16>,
) -> Result<ResolvedDonation, ConfigError> {
    match chain {
        Chain::Bitcoin => {
            let parsed = donation_address
                .map(|address| parse_payout_address(address, chain, network, None))
                .transpose()?;
            Ok(ResolvedDonation {
                address: parsed,
                basis_points: donation,
                ..ResolvedDonation::default()
            })
        }
        Chain::BitcoinCash => {
            let bitcoin_cash_network = bitcoin_cash_network.ok_or_else(|| ConfigError {
                message: "bitcoin_cash_network is required when chain is bitcoin-cash".to_string(),
            })?;
            let Some(address) = donation_address else {
                // A donation with nowhere to pay it is ignored, not refused:
                // configs written before donation_address existed set only
                // donation, and the node must still start with them.
                return Ok(ResolvedDonation {
                    ignored_basis_points: donation.filter(|basis_points| *basis_points > 0),
                    ..ResolvedDonation::default()
                });
            };
            let configured =
                parse_payout_address(address, chain, network, Some(bitcoin_cash_network))?;
            match donation.unwrap_or(DEFAULT_BITCOIN_CASH_DONATION) {
                0 => Ok(ResolvedDonation {
                    miner_address: Some(configured),
                    ..ResolvedDonation::default()
                }),
                basis_points => Ok(ResolvedDonation {
                    address: Some(configured.clone()),
                    basis_points: Some(basis_points),
                    miner_address: Some(configured),
                    ignored_basis_points: None,
                }),
            }
        }
    }
}

/// Reject donation and fee basis points the payout cannot honor.
///
/// Each cut is a share of what is left, so each must be at most 100%. On a
/// Bitcoin Cash node each must also stay within [`MAX_BITCOIN_CASH_CUT`]
/// on its own, which its peers enforce on every share it mines.
fn validate_cuts(chain: Chain, donation: Option<u16>, fee: Option<u16>) -> Result<(), ConfigError> {
    let donation = donation.unwrap_or(0);
    let fee = fee.unwrap_or(0);
    if donation > MAX_BASIS_POINTS || fee > MAX_BASIS_POINTS {
        return Err(ConfigError {
            message: format!(
                "donation and fee are basis points and must each be at most {MAX_BASIS_POINTS}"
            ),
        });
    }
    if chain == Chain::BitcoinCash
        && (donation > MAX_BITCOIN_CASH_CUT || fee > MAX_BITCOIN_CASH_CUT)
    {
        return Err(ConfigError {
            message: format!(
                "donation ({donation}) and fee ({fee}) on bitcoin-cash must each be at most \
                 {MAX_BITCOIN_CASH_CUT} basis points; peers reject shares above it"
            ),
        });
    }
    Ok(())
}

#[cfg(any(test, feature = "test-utils"))]
impl StratumConfig<Raw> {
    /// Helper for tests to create a basic StratumConfig
    /// Uses regtest network by default with a valid regtest address
    pub fn new_for_test_default() -> Self {
        StratumConfig {
            hostname: "127.0.0.1".to_string(),
            port: None,
            start_difficulty: 1,
            minimum_difficulty: 1,
            maximum_difficulty: Some(1000),
            solo_address: None,
            zmqpubhashblock: "tcp://127.0.0.1:28332".to_string(),
            node_p2p_address: None,
            bootstrap_address: "tb1qyazxde6558qj6z3d9np5e6msmrspwpf6k0qggk".to_string(),
            donation_address: None,
            donation: None,
            fee_address: None,
            fee: None,
            miner_address: None,
            network: bitcoin::Network::Signet,
            chain: Chain::Bitcoin,
            bitcoin_cash_network: None,
            sv2_port: Some(3336),
            sv2_authority_public_key: None,
            sv2_authority_secret_key: None,
            sv2_cert_validity_secs: None,
            sv2_coinbase_only: default_sv2_coinbase_only(),
            template_source: TemplateSource::Rpc,
            template_provider_address: None,
            template_provider_authority_public_key: None,
            template_provider_proxy: None,
            version_mask: DEFAULT_VERSION_MASK,
            ignore_difficulty: None,
            pool_signature: None,
            node_label: None,
            max_connections: None,
            tls_port: None,
            tls_cert_path: None,
            tls_key_path: None,
            wait_for_chain_sync: true,
            mode: PoolMode::default(),
            merge_mining_tokens: None,
            payout_level: None,
            spend_cost: None,
            bootstrap_address_parsed: None,
            donation_address_parsed: None,
            miner_donation_address_parsed: None,
            ignored_donation: None,
            fee_address_parsed: None,
            miner_address_parsed: None,
            bch_miner_address: None,
            sv2_authority: None,
            template_provider: None,
            _state: PhantomData,
        }
    }
}

/// The `network` of a config that leaves it out, as a Bitcoin Cash config
/// may: Bitcoin Cash derives it from `bitcoin_cash_network`, and
/// [`Config::load`] refuses a Bitcoin config without one, so this value is
/// never used to mine.
fn default_unset_network() -> bitcoin::Network {
    bitcoin::Network::Bitcoin
}

/// Helper function to deserialize the network from the config file.
/// Possible values are: main, test, testnet4, signet, regtest
fn deserialize_network<'de, D>(deserializer: D) -> Result<bitcoin::Network, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let network_string: String = serde::Deserialize::deserialize(deserializer)?;
    bitcoin::Network::from_core_arg(&network_string).map_err(serde::de::Error::custom)
}

fn deserialize_version_mask<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let hex_string: String = serde::Deserialize::deserialize(deserializer)?;
    i32::from_str_radix(&hex_string, 16).map_err(serde::de::Error::custom)
}

/// Reads one string or a list of them, so a setting that held one address
/// may hold several. One string may list several with commas between them, as
/// an environment variable does. Empty strings count as none.
fn deserialize_one_or_many_strings<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }

    let mut strings: Vec<String> = match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(string) => string
            .split(',')
            .map(|part| part.trim().to_string())
            .collect(),
        OneOrMany::Many(strings) => strings,
    };
    strings.retain(|string| !string.is_empty());
    Ok(strings)
}

#[derive(Debug, Deserialize, Clone)]
pub struct NetworkConfig {
    /// One multiaddr string or a list of multiaddrs to listen on, e.g.
    /// `["/ip4/0.0.0.0/tcp/6886", "/ip6/::/tcp/6886"]`. An empty string
    /// listens on nothing.
    #[serde(deserialize_with = "deserialize_one_or_many_strings")]
    pub listen_address: Vec<String>,
    /// Peers to dial at startup and reconnect to with backoff. Optional;
    /// when absent the node finds peers through DNS seeds, Nostr and the
    /// built-in seed addresses.
    #[serde(default)]
    pub dial_peers: Vec<String>,
    pub max_pending_incoming: u32,
    pub max_pending_outgoing: u32,
    pub max_established_incoming: u32,
    pub max_established_outgoing: u32,
    pub max_established_per_peer: u32,
    pub max_workbase_per_second: u32,
    pub max_userworkbase_per_second: u32,
    pub max_miningshare_per_second: u32,
    pub max_inventory_per_second: u32,
    pub max_transaction_per_second: u32,
    pub max_requests_per_second: u64,
    pub dial_timeout_secs: u64,
    /// IP addresses to block from connecting. Connections from these IPs
    /// are immediately disconnected.
    #[serde(default)]
    pub blocked_ips: Vec<String>,
    /// Optional external address override for nodes behind NAT: one multiaddr
    /// string or a list of multiaddrs. All listed addresses are advertised to
    /// peers via Identify and announced on Nostr.
    /// Format: Multiaddr string, e.g. "/ip4/203.0.113.1/tcp/6884", a Tor
    /// onion service's "/onion3/<address>:6884", or an I2P destination's
    /// "/garlic32/<address>".
    #[serde(default, deserialize_with = "deserialize_one_or_many_strings")]
    pub external_address: Vec<String>,
    // Fall back to the built-in DNS seeds for this network when no peer is
    // connected. Seeds are queried at startup without dial_peers, or 10s
    // after startup when dial_peers are set but none connected, and again
    // every 10 minutes while no peer is connected. Set false for a node that
    // asks none.
    //
    // A Bitcoin Cash node takes the seeds of its `bitcoin_cash_network`,
    // never Bitcoin's.
    #[serde(default = "default_dns_seed")]
    pub dns_seed: bool,
    /// A Tor SOCKS5 proxy, `host:port` (Tor's default is `127.0.0.1:9050`),
    /// through which the node dials `/onion3` peers, as Bitcoin Cash Node's
    /// `-onion` does. Unset, the node uses `127.0.0.1:9050` once Tor's
    /// control port has made its onion service (`listen_onion`), as Bitcoin
    /// Cash Node does, and until then neither dials nor learns onion
    /// addresses. Other addresses are dialed directly, unless
    /// `proxy_clearnet` is on.
    #[serde(default)]
    pub tor_proxy: Option<String>,
    /// Announce this node only as a Tor onion service or I2P destination,
    /// as Bitcoin Cash Node's `-discover=0` with an onion `-externalip`:
    /// peers learn only an `/onion3` or `/garlic32` `external_address`, or
    /// the services `listen_onion` and `listen_i2p` make. The node takes no
    /// address from what peers observe and never makes a listen address its
    /// external one. An IP `external_address` stops it at start. It
    /// announces on Nostr only through Tor: a relay it reached directly would
    /// see its IP beside its onion or I2P address. An `onlynet` without
    /// `"ipv4"` and `"ipv6"` turns this on too
    /// ([`NetworkConfig::announces_no_clearnet`]). It governs what the node
    /// announces, not what it dials. Default false.
    #[serde(default)]
    pub onion_only: bool,
    /// Make this node a Tor onion service through Tor's control port
    /// (`tor_control`), as Bitcoin Cash Node's `-listenonion` does, so
    /// peers with Tor reach it at `/onion3/<address>:<port>`, the port being
    /// the network's default P2P port (6884, or 6886 on chipnet). The service
    /// forwards to the node's `listen_address`, and its key is kept in
    /// `onion_v3_private_key` beside the store, so the address survives
    /// restarts. Off when the node does not listen, its `external_address`
    /// is an onion address already, or `onlynet` leaves onion out. While no
    /// Tor answers the node tries again now and then, logging at debug
    /// only. Default true.
    #[serde(default = "default_listen_onion")]
    pub listen_onion: bool,
    /// Tor's control port, `host:port`, as Bitcoin Cash Node's
    /// `-torcontrol`. Default [`DEFAULT_TOR_CONTROL`].
    #[serde(default = "default_tor_control")]
    pub tor_control: String,
    /// The password for Tor's control port (`HASHEDPASSWORD`), as Bitcoin
    /// Cash Node's `-torpassword`. Unset, the node authenticates with no
    /// password or with the cookie file of Tor (`COOKIE`), which sends the
    /// cookie itself to whatever answers on `tor_control`; a password is the
    /// stronger choice.
    #[serde(default)]
    pub tor_password: Option<String>,
    /// The SAM bridge of an I2P router, `host:port`, as Bitcoin Core's
    /// `-i2psam` (i2pd and Java I2P listen on `127.0.0.1:7656`). Set, the
    /// node opens an I2P session there, dials `/garlic32/<address>` peers
    /// through it, and with `listen_i2p` accepts I2P peers too. I2P speaks
    /// no ports: SAM 3.1, as Bitcoin Core, so an I2P address has none.
    /// Unset, the node neither dials nor learns I2P addresses.
    #[serde(default)]
    pub i2p_sam: Option<String>,
    /// Accept I2P peers, as Bitcoin Core's `-i2pacceptincoming`: the node's
    /// I2P destination forwards inbound streams to its `listen_address`,
    /// and peers reach it at `/garlic32/<address>`. The destination's key is
    /// kept in `i2p_private_key` beside the store, so the address survives
    /// restarts; with `ephemeral_node_key` it is new on every start. Off,
    /// or when the node does not listen, the session is transient and only
    /// dials. Needs `i2p_sam`. Default true.
    #[serde(default = "default_listen_i2p")]
    pub listen_i2p: bool,
    /// Dial IPv4, IPv6 and host-name peers through `tor_proxy` too, names
    /// unresolved, as Bitcoin Cash Node's `-proxy` does. The node's own TCP
    /// then only listens, and it resolves no host name itself: DNS seeds are
    /// skipped and Nostr relays are reached through `tor_proxy`. The peers
    /// it dials see a Tor exit, so it takes no address from what they
    /// observe, as `-proxy` sets `-discover=0`. Most exits refuse the ports
    /// of pool nodes, so a peer that also has an onion address is dialed at
    /// both. Needs `tor_proxy`.
    #[serde(default)]
    pub proxy_clearnet: bool,
    /// The networks the node dials peers on, as Bitcoin Cash Node's
    /// `-onlynet`: any of `"ipv4"`, `"ipv6"`, `"onion"`, `"i2p"` and
    /// `"yggdrasil"`. Unset, it dials IPv4, IPv6, Yggdrasil (when this host
    /// has a `200::/7` address), through a Tor proxy onion peers, and through
    /// an I2P SAM bridge (`i2p_sam`) I2P peers. A host name is clearnet:
    /// `/dns4` is IPv4, `/dns6` IPv6, `/dns` either. With `"onion"`, `"i2p"`
    /// or `"yggdrasil"` alone (no `"ipv4"` or `"ipv6"`), the node opens no
    /// clearnet connection, skips DNS seeds, and announces only addresses on
    /// those non-clearnet networks (with `onion_only`, only onion and I2P).
    /// `"onion"` needs `tor_proxy`, or `listen_onion`, whose service brings
    /// the default Tor SOCKS port, as `-listenonion` does; `"i2p"` needs
    /// `i2p_sam`.
    #[serde(default)]
    pub onlynet: Option<Vec<PeerNetwork>>,
    /// DNS seed hostnames that replace the built-in ones, so a new seed can
    /// be used before a release names it. Their A/AAAA records list
    /// long-running nodes on the network's seed port (6884 on Bitcoin Cash
    /// mainnet, 6886 on chipnet), or on the port an entry names as
    /// `host:port`.
    #[serde(default)]
    pub dns_seed_hosts: Vec<String>,
    /// The DNS port of a Freedom Names node, `ip:port`: `127.0.0.1:8053` for
    /// one on this computer. Set, `.fn` names in `dial_peers` and
    /// `dns_seed_hosts` are looked up there and nowhere else, with
    /// `/etc/resolv.conf` left as it is; every other name goes to the
    /// resolver of the system. Unset, `.fn` names go there too.
    #[serde(default)]
    pub freedom_names_dns: Option<String>,
    /// Dial the seed nodes whose addresses are built in (or those in
    /// `fixed_seed_addresses`) when the node has no peer a minute after its
    /// start, as Bitcoin Core does with its fixed seeds, and again every 10
    /// minutes while it has none. Unset, the built-in ones follow the built-in
    /// DNS seeds, so that `dns_seed = false` or `dns_seed_hosts` of its own
    /// still keeps a pool apart ([`NetworkConfig::uses_fixed_seeds`]).
    #[serde(default)]
    pub fixed_seeds: Option<bool>,
    /// Addresses to dial instead of the built-in ones.
    #[serde(default)]
    pub fixed_seed_addresses: Vec<String>,
    /// File holding this node's libp2p identity, whose public key is its
    /// peer ID. Created on the first start and read on every start after,
    /// so peers, saved peer lists and announcements keep finding the node
    /// under one peer ID. Default: `p2p_node_key` in the directory holding
    /// the store (`NetworkConfig::node_key_file`).
    #[serde(default)]
    pub node_key_path: Option<String>,
    /// Give the node a new peer ID on every start instead, as it had before
    /// identities were kept. Nothing then links a node's peer ID across
    /// restarts, but peers and announcements forget it each time.
    #[serde(default)]
    pub ephemeral_node_key: bool,
    /// Nostr relays the node announces itself on and, while it has fewer
    /// than 8 peers, asks for other nodes' announcements. Default
    /// [`DEFAULT_NOSTR_RELAYS`]; an empty list keeps the node off Nostr.
    #[serde(default = "default_nostr_relays")]
    pub nostr_relays: Vec<String>,
    /// Publish `external_address`, which the operator says is reachable, and
    /// the onion, I2P and Yggdrasil addresses the node has, on the relays, so
    /// nodes short of peers can dial this one. Without an IP address in
    /// `external_address` the node announces only through a Tor proxy, as the
    /// relays would otherwise see its IP beside those addresses. Default true.
    #[serde(default = "default_nostr_announce")]
    pub nostr_announce: bool,
    /// Outgoing peers the node keeps. While it has fewer, it dials a peer it
    /// learned of through Kademlia or Identify at a public IP address, one a
    /// second, never past `max_established_outgoing` and never in an IPv4
    /// /16 or IPv6 /32 where it already has an outgoing peer (`dial_peers`
    /// do not count). Connections Kademlia opens for a lookup close once no
    /// lookup needs them. 0 turns both off.
    #[serde(default = "default_target_outgoing_peers")]
    pub target_outgoing_peers: u32,
    /// Optional operator-supplied trusted share checkpoint in `"HEIGHT:HASH"`
    /// form. Combined with the release built-in trusted share when both exist.
    #[serde(default)]
    pub trusted_share: Option<String>,
}

/// A network the node can dial peers on, named as Bitcoin Cash Node names
/// them for `-onlynet`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerNetwork {
    /// `/ip4` addresses and `/dns4` host names.
    Ipv4,
    /// `/ip6` addresses and `/dns6` host names.
    Ipv6,
    /// `/onion3` addresses, dialed through `tor_proxy`, or through the
    /// default Tor SOCKS port once the Tor control port has made the onion
    /// service of the node.
    Onion,
    /// `/garlic32` addresses, dialed through the I2P SAM bridge `i2p_sam`.
    I2p,
    /// `/ip6` addresses in Yggdrasil's `200::/7` range (nodes `200::/8`,
    /// subnets `300::/8`), dialed directly when this host has a Yggdrasil
    /// address.
    Yggdrasil,
}

fn default_dns_seed() -> bool {
    true
}

fn default_listen_onion() -> bool {
    true
}

fn default_listen_i2p() -> bool {
    true
}

/// Tor's control port where Tor runs with its defaults, as Bitcoin Cash
/// Node's `-torcontrol` default.
pub const DEFAULT_TOR_CONTROL: &str = "127.0.0.1:9051";

fn default_tor_control() -> String {
    DEFAULT_TOR_CONTROL.to_string()
}

/// Public Nostr relays a node uses by default, run by different operators. On
/// 2026-12-25 each took an announcement and gave it back, five through Tor too.
pub const DEFAULT_NOSTR_RELAYS: [&str; 6] = [
    "wss://nos.lol",
    "wss://relay.primal.net",
    "wss://relay.nostr.net",
    "wss://relay.snort.social",
    "wss://nostr.bitcoiner.social",
    "wss://relay.nostrcheck.me",
];

fn default_nostr_relays() -> Vec<String> {
    DEFAULT_NOSTR_RELAYS
        .iter()
        .map(|relay| relay.to_string())
        .collect()
}

fn default_nostr_announce() -> bool {
    true
}

/// File name of the node identity when `node_key_path` is not set.
pub const DEFAULT_NODE_KEY_FILE: &str = "p2p_node_key";

/// File name of the saved book of known peers, beside the store.
pub const DEFAULT_PEER_BOOK_FILE: &str = "p2p_peers.json";

/// File name of the onion service's key, beside the store, as Bitcoin Cash
/// Node names it.
pub const DEFAULT_ONION_KEY_FILE: &str = "onion_v3_private_key";

/// File name of the I2P destination's key, beside the store, as Bitcoin Core
/// names it.
pub const DEFAULT_I2P_KEY_FILE: &str = "i2p_private_key";

/// File name of the operator name this node generated for its coinbase tag,
/// beside the store.
pub const DEFAULT_OPERATOR_NAME_FILE: &str = "operator_name";

impl NetworkConfig {
    /// Where this node keeps its libp2p identity: `node_key_path`, else
    /// [`DEFAULT_NODE_KEY_FILE`] in the directory holding `store_path`.
    /// `None` with `ephemeral_node_key`.
    pub fn node_key_file(&self, store_path: &str) -> Option<std::path::PathBuf> {
        if self.ephemeral_node_key {
            return None;
        }
        Some(match &self.node_key_path {
            Some(path) => std::path::PathBuf::from(path),
            None => std::path::Path::new(store_path)
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join(DEFAULT_NODE_KEY_FILE),
        })
    }

    /// Where this node saves its book of known peers:
    /// [`DEFAULT_PEER_BOOK_FILE`] in the directory holding `store_path`.
    /// `None` with `ephemeral_node_key`, which keeps nothing that links a
    /// node's restarts.
    pub fn peer_book_file(&self, store_path: &str) -> Option<std::path::PathBuf> {
        if self.ephemeral_node_key {
            return None;
        }
        Some(
            std::path::Path::new(store_path)
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join(DEFAULT_PEER_BOOK_FILE),
        )
    }

    /// Where this node keeps the operator name it generated because
    /// `pool_signature` named none: [`DEFAULT_OPERATOR_NAME_FILE`] in the
    /// directory holding `store_path`.
    ///
    /// The name is made on the first start that needs one and read again on
    /// every later start, so the coinbase tag keeps the same operator across
    /// restarts. `pool_signature` names an operator and this file is left
    /// alone; removing it later brings the generated name back. The file
    /// keeps no key material and no peer identity, so `ephemeral_node_key`
    /// leaves it in place.
    pub fn operator_name_file(&self, store_path: &str) -> std::path::PathBuf {
        std::path::Path::new(store_path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(DEFAULT_OPERATOR_NAME_FILE)
    }

    /// Where this node keeps its onion service's key (`listen_onion`):
    /// [`DEFAULT_ONION_KEY_FILE`] in the directory holding `store_path`.
    /// `None` with `ephemeral_node_key`, whose onion address is new on every
    /// start as its peer ID is.
    pub fn onion_key_file(&self, store_path: &str) -> Option<std::path::PathBuf> {
        if self.ephemeral_node_key {
            return None;
        }
        Some(
            std::path::Path::new(store_path)
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join(DEFAULT_ONION_KEY_FILE),
        )
    }

    /// Where this node keeps its I2P destination's key (`listen_i2p`):
    /// [`DEFAULT_I2P_KEY_FILE`] in the directory holding `store_path`.
    /// `None` with `ephemeral_node_key`, whose I2P address is new on every
    /// start as its peer ID is.
    pub fn i2p_key_file(&self, store_path: &str) -> Option<std::path::PathBuf> {
        if self.ephemeral_node_key {
            return None;
        }
        Some(
            std::path::Path::new(store_path)
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join(DEFAULT_I2P_KEY_FILE),
        )
    }

    /// Whether `onlynet` lets the node dial peers on `network`: it lists
    /// `network`, or there is no `onlynet`.
    pub fn onlynet_allows(&self, network: PeerNetwork) -> bool {
        self.onlynet
            .as_ref()
            .is_none_or(|networks| networks.contains(&network))
    }

    /// Whether the node dials peers on `network` from the start: one
    /// `onlynet` allows, onion only through a `tor_proxy` and I2P only
    /// through an `i2p_sam`. Without a `tor_proxy`, onion peers become
    /// dialable once the Tor control port has made the onion service of the
    /// node, through the default Tor SOCKS port, if `onlynet` allows onion.
    pub fn dials(&self, network: PeerNetwork) -> bool {
        self.onlynet_allows(network)
            && match network {
                PeerNetwork::Ipv4 | PeerNetwork::Ipv6 => true,
                PeerNetwork::Onion => self.tor_proxy.is_some(),
                PeerNetwork::I2p => self.i2p_sam.is_some(),
                PeerNetwork::Yggdrasil => !self.proxy_clearnet,
            }
    }

    /// Whether the node opens clearnet connections of its own: it dials
    /// IPv4 or IPv6 peers, and not through `tor_proxy` (`proxy_clearnet`).
    /// Otherwise it resolves no host name either: it skips DNS seeds and
    /// reaches Nostr relays through Tor.
    pub fn dials_clearnet_directly(&self) -> bool {
        !self.proxy_clearnet && (self.dials(PeerNetwork::Ipv4) || self.dials(PeerNetwork::Ipv6))
    }

    /// Where `.fn` names are looked up, or None when they go to the resolver
    /// of the system or the node resolves no name itself. Loading refuses an
    /// address that does not parse.
    pub fn freedom_names_server(&self) -> Option<SocketAddr> {
        if self.proxy_clearnet {
            return None;
        }
        self.freedom_names_dns.as_deref()?.parse().ok()
    }

    /// Whether the node falls back on seed nodes by address: as
    /// `fixed_seeds` says, or when unset, with `fixed_seed_addresses` listing
    /// some, or while the node asks the built-in DNS seeds, which name the
    /// same nodes as the built-in addresses.
    pub fn uses_fixed_seeds(&self) -> bool {
        let built_in_dns_seeds = self.dns_seed && self.dns_seed_hosts.is_empty();
        self.fixed_seeds
            .unwrap_or(built_in_dns_seeds || !self.fixed_seed_addresses.is_empty())
    }

    /// Whether the node announces no clearnet address: `onion_only`, with
    /// which it announces only onion and I2P addresses, or an `onlynet` that
    /// allows neither IPv4 nor IPv6, as Bitcoin Cash Node advertises no
    /// address on a network it does not reach.
    pub fn announces_no_clearnet(&self) -> bool {
        let clearnet =
            self.onlynet_allows(PeerNetwork::Ipv4) || self.onlynet_allows(PeerNetwork::Ipv6);
        self.onion_only || !clearnet
    }
}

fn default_target_outgoing_peers() -> u32 {
    16
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            listen_address: Vec::new(),
            dial_peers: vec![],
            max_pending_incoming: 10,
            max_pending_outgoing: 10,
            // Each outgoing peer is another node's inbound one: with 16
            // outgoing a node takes 16 on average, and 128 is room for that
            // while one node in four accepts inbound connections.
            max_established_incoming: 128,
            max_established_outgoing: 50,
            // Two, not one: when two nodes dial each other at the same moment
            // each can keep its own outbound connection and refuse the other's
            // inbound one, so with a limit of one both connections close and
            // they retry. A second slot lets both survive. More only duplicates
            // traffic, as libp2p multiplexes every protocol over one connection.
            max_established_per_peer: 2,
            max_workbase_per_second: 10,
            max_userworkbase_per_second: 10,
            max_miningshare_per_second: 100,
            max_inventory_per_second: 100,
            max_transaction_per_second: 100,
            max_requests_per_second: 100,
            dial_timeout_secs: 10,
            blocked_ips: vec![],
            external_address: Vec::new(),
            dns_seed: true,
            tor_proxy: None,
            onion_only: false,
            listen_onion: true,
            tor_control: default_tor_control(),
            tor_password: None,
            i2p_sam: None,
            listen_i2p: true,
            proxy_clearnet: false,
            onlynet: None,
            dns_seed_hosts: vec![],
            freedom_names_dns: None,
            fixed_seeds: None,
            fixed_seed_addresses: vec![],
            node_key_path: None,
            ephemeral_node_key: false,
            nostr_relays: default_nostr_relays(),
            nostr_announce: true,
            target_outgoing_peers: default_target_outgoing_peers(),
            trusted_share: None,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct StoreConfig {
    pub path: String,
    /// Time-to-live for PPLNS shares (in days)
    #[serde(default = "default_pplns_ttl_days")]
    pub pplns_ttl_days: u64,
    /// Keep the whole weak shares a Bitcoin Cash share carries until its body
    /// is pruned, two payout depths below the tip, as an explorer or an
    /// archive wants. By default (false) they are pruned one payout depth
    /// below the tip, and their leaf root and summary stay with the body;
    /// either way the node serves every body a syncing peer asks for.
    #[serde(default)]
    pub keep_whole_weak_shares: bool,
}

/// Folder name of the saved pending payout trees, beside the store.
pub const DEFAULT_PAYOUT_TREE_FOLDER: &str = "payout_trees";

impl StoreConfig {
    /// Where the payout tree executor keeps a copy of every pending payout
    /// tree: [`DEFAULT_PAYOUT_TREE_FOLDER`] in the directory holding the
    /// store, beside the node key, so deleting the store directory on a flag
    /// day keeps it.
    pub fn payout_tree_folder(&self) -> std::path::PathBuf {
        std::path::Path::new(&self.path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(DEFAULT_PAYOUT_TREE_FOLDER)
    }
}

fn default_wait_for_chain_sync() -> bool {
    true
}

/// Coinbase-Only is taken from every client unless the operator refuses it.
fn default_sv2_coinbase_only() -> bool {
    true
}

fn default_pplns_ttl_days() -> u64 {
    7
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct LoggingConfig {
    /// Log to file if specified
    pub file: Option<String>,
    /// Log level (defaults to "info")
    #[serde(default = "default_log_level")]
    pub level: String,
    /// Directory for stats
    #[serde(default = "default_stats_dir")]
    pub stats_dir: String,
    /// Log to stdout if `true`
    #[serde(default = "default_log_console")]
    pub console: Option<bool>,
}

fn default_log_console() -> Option<bool> {
    Some(true)
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_stats_dir() -> String {
    "./logs/stats".to_string()
}

#[derive(Deserialize, Clone)]
pub struct ApiConfig {
    /// The address the API server listens on: an IP literal or a
    /// hostname. A hostname is resolved at startup and the server
    /// listens on every address it resolves to. Prefer an IP literal
    /// in production so the bound addresses do not depend on DNS.
    pub hostname: String,
    /// The port for the API server
    pub port: u16,
    /// Optional authentication username
    pub auth_user: Option<String>,
    /// Optional authentication token (salt$hmac format, used by the server)
    pub auth_token: Option<String>,
    /// Optional raw password for CLI client authentication (not used by server)
    pub auth_password: Option<String>,
    /// Enable permissive CORS for the API server
    #[serde(default)]
    pub cors_allowed: bool,
    /// Serve the dashboard, a `web_root` frontend and the read-only share
    /// chain routes (including `GET /peers` and a tokenless `/ws`
    /// connection) they read without the API's authentication, for a
    /// public node. The node's own routes (`/metrics`, `/blocked_ips`,
    /// `/jd_prepare`) answer only a request with the login, and peers' IP
    /// addresses and ports are left out of `/peers` and the dashboard for one
    /// without it; with no login configured, for every request.
    #[serde(default)]
    pub public_dashboard: bool,
    /// A folder holding a self-hosted frontend's build, served for every
    /// path no API route takes. Any frontend that builds to static files
    /// works, such as TypeScript or Rust compiled to WebAssembly.
    pub web_root: Option<String>,
}

impl ApiConfig {
    /// Where this computer reaches the API, such as `http://127.0.0.1:46884`:
    /// one that listens on every address is on loopback too.
    pub fn local_url(&self) -> String {
        let host = match self.hostname.parse::<IpAddr>() {
            Ok(address) if address.is_unspecified() => "127.0.0.1".to_string(),
            Ok(IpAddr::V6(address)) => format!("[{address}]"),
            _ => self.hostname.clone(),
        };
        format!("http://{host}:{}", self.port)
    }

    /// Validate that API server authentication is either completely absent or
    /// carries both a non-empty `auth_user` and a well-formed `auth_token`
    /// (`salt$hmac`). A half-configured login leaves the server open because
    /// `auth_middleware` requires both fields.
    pub fn validate_server_auth(&self) -> Result<(), String> {
        self.validate_auth(true)
    }

    /// Shared check for `Config::load` (allowing `auth_user` + `auth_password`
    /// without `auth_token` for CLI/TUI client configs) and server startup
    /// (requiring `auth_token` whenever `auth_user` is set).
    fn validate_auth(&self, require_token_with_user: bool) -> Result<(), String> {
        if self.auth_user.as_deref() == Some("") {
            return Err("[api] auth_user must not be empty".to_string());
        }
        if self.auth_token.as_deref() == Some("") {
            return Err("[api] auth_token must not be empty".to_string());
        }
        if let Some(token) = &self.auth_token {
            let mut parts = token.split('$');
            let valid = matches!(
                (parts.next(), parts.next(), parts.next()),
                (Some(salt), Some(hmac), None) if !salt.is_empty() && !hmac.is_empty()
            );
            if !valid {
                return Err(
                    "[api] auth_token must be in salt$hmac format (generate it with p2poolv2_cli gen-auth)"
                        .to_string(),
                );
            }
        }
        match (&self.auth_user, &self.auth_token) {
            (Some(_), None) if require_token_with_user && self.auth_password.is_some() => Err(
                "[api] auth_user is set without auth_token; auth_password is only for CLI and TUI clients, and the node checks auth_token (generate both with p2poolv2_cli gen-auth)"
                    .to_string(),
            ),
            (Some(_), None) if require_token_with_user || self.auth_password.is_none() => Err(
                "[api] auth_user is set without auth_token; set both (generate them with p2poolv2_cli gen-auth) or remove auth_user"
                    .to_string(),
            ),
            (None, Some(_)) => Err(
                "[api] auth_token is set without auth_user; set both (generate them with p2poolv2_cli gen-auth) or remove auth_token"
                    .to_string(),
            ),
            _ => Ok(()),
        }
    }
}

/// Custom Debug to redact password
impl std::fmt::Debug for ApiConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApiConfig")
            .field("hostname", &self.hostname)
            .field("port", &self.port)
            .field("auth_user", &self.auth_user)
            .field("auth_token", &"[redacted]")
            .field("auth_password", &"[redacted]")
            .field("cors_allowed", &self.cors_allowed)
            .field("public_dashboard", &self.public_dashboard)
            .field("web_root", &self.web_root)
            .finish()
    }
}

/// Configuration for the Electrum wallet server.
///
/// The server speaks Electrum JSON-RPC over plain TCP and is meant for the
/// operator's own wallet only, so it binds localhost by default and has no
/// TLS or client authentication. It is off unless the `[electrum]` section
/// enables it.
#[derive(Debug, Deserialize, Clone)]
pub struct ElectrumConfig {
    /// Start the Electrum server with the node
    #[serde(default)]
    pub enabled: bool,
    /// The hostname the Electrum server binds to
    #[serde(default = "default_electrum_hostname")]
    pub hostname: String,
    /// The port the Electrum server binds to
    #[serde(default = "default_electrum_port")]
    pub port: u16,
    /// Maximum number of concurrent wallet connections
    #[serde(default = "default_electrum_max_connections")]
    pub max_connections: u32,
}

fn default_electrum_hostname() -> String {
    "127.0.0.1".to_string()
}

/// Conventional Electrum TCP port.
fn default_electrum_port() -> u16 {
    50001
}

/// Local wallets only, so a small cap is plenty.
fn default_electrum_max_connections() -> u32 {
    64
}

impl Default for ElectrumConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            hostname: default_electrum_hostname(),
            port: default_electrum_port(),
            max_connections: default_electrum_max_connections(),
        }
    }
}

/// How eagerly the node earns extra fees with special transactions
/// (`[out_of_band] preset`).
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OutOfBandPreset {
    /// The lab's numbers: a transaction pays three times what it can cost.
    #[default]
    Balanced,
    /// Half of that margin, and more of them in a block.
    MaxEarnings,
    /// Ten times the cost, and few of them in a block.
    Careful,
    /// The service does not run.
    Off,
}

/// What a preset stands for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutOfBandLimits {
    /// How many times the expected orphan loss the bar asks for.
    pub margin: f64,
    /// Held payloads one template takes at most.
    pub max_payloads: usize,
    /// Check time, in milliseconds, the payloads of one template may take
    /// in all. With one-minute blocks a second is about a 2% orphan chance
    /// per hop.
    pub max_check_ms: u64,
}

impl OutOfBandPreset {
    fn limits(self) -> OutOfBandLimits {
        match self {
            Self::Balanced | Self::Off => OutOfBandLimits {
                margin: 3.0,
                max_payloads: 20,
                max_check_ms: 1_000,
            },
            Self::MaxEarnings => OutOfBandLimits {
                margin: 1.5,
                max_payloads: 50,
                max_check_ms: 2_000,
            },
            Self::Careful => OutOfBandLimits {
                margin: 10.0,
                max_payloads: 5,
                max_check_ms: 250,
            },
        }
    }
}

/// The out-of-band service (`[out_of_band]`): it checks transactions that
/// consensus allows but default relay refuses, prices them, and mines them
/// in this node's templates for their own fee, which PPLNS splits like any
/// other. See `docs/out-of-band/`.
///
/// On by default on a Bitcoin Cash P2Pool node whose templates hold their
/// transactions (`template_source = "rpc"` or `"sv2"`); off with
/// `"rpc_light"`, whose node keeps the transactions. The service inserts
/// held transactions into this node's templates, so standard SV2 jobs carry
/// them. Job Declaration clients build their own template: Coinbase-Only
/// blocks never carry them, and Full-Template clients need the service on
/// their side. A Template Provider's transactions do not make way for a held
/// one. The protections for 0-conf (the public mempool wins, no replacement,
/// clean jobs) have no setting. Every other value has a default worked out in
/// the lab.
#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct OutOfBandConfig {
    /// "Earn extra fees from special transactions", and how eagerly.
    #[serde(default)]
    pub preset: OutOfBandPreset,
    /// The node's raw transaction feed (BCHN `-zmqpubrawtx`), so a public
    /// spend of a held transaction's coin drops it at once. Without it the
    /// service finds such a spend on the next template, up to a poll
    /// later.
    #[serde(default)]
    pub zmqpubrawtx: Option<String>,
    /// Check proposals on the first `[[submit_nodes]]` node rather than on
    /// `[bitcoinrpc]`'s. A proposal holds BCHN's main lock while it runs.
    #[serde(default = "default_true")]
    pub check_on_submit_node: bool,
    /// Bytes of held transactions at most.
    #[serde(default = "default_out_of_band_max_held_bytes")]
    pub max_held_bytes: u64,
    /// Bytes of transactions that passed every check but wait for room, at
    /// most. Those dropped for a spent coin are remembered beside them, up to
    /// `max_held_bytes`, in case a reorg brings the coin back.
    #[serde(default = "default_out_of_band_max_held_bytes")]
    pub max_waiting_bytes: u64,
    /// Bytes of transactions the checking node gave no verdict on yet, at
    /// most.
    #[serde(default = "default_out_of_band_max_held_bytes")]
    pub max_unchecked_bytes: u64,
    /// [`OutOfBandLimits::max_payloads`], instead of the preset's.
    #[serde(default)]
    pub max_payloads: Option<usize>,
    /// [`OutOfBandLimits::max_check_ms`], instead of the preset's.
    #[serde(default)]
    pub max_check_ms: Option<u64>,
    /// Inputs one payload may have at most.
    #[serde(default = "default_out_of_band_max_inputs")]
    pub max_inputs: usize,
    /// The ordinary fee, in satoshis per 1,000 bytes.
    #[serde(default = "default_out_of_band_ordinary_fee_per_kb")]
    pub ordinary_fee_per_kb: u64,
    /// One round trip between pool nodes, in milliseconds.
    #[serde(default = "default_out_of_band_round_trip_ms")]
    pub round_trip_ms: u64,
    /// The bandwidth a block travels at, in megabits per second.
    #[serde(default = "default_out_of_band_bandwidth_mbit")]
    pub bandwidth_mbit: u64,
    /// Hops a block crosses before most of the network has it.
    #[serde(default = "default_out_of_band_hops")]
    pub hops: u32,
    /// [`OutOfBandLimits::margin`], instead of the preset's.
    #[serde(default)]
    pub margin: Option<f64>,
    /// How much more, in percent of the bar, a transaction that came in an
    /// envelope pays: 100 is twice the bar.
    #[serde(default = "default_out_of_band_envelope_surcharge_percent")]
    pub envelope_surcharge_percent: u32,
    /// The least an envelope's commit burns, in satoshis per 1,000 bytes
    /// of transaction it claims.
    #[serde(default = "default_out_of_band_envelope_price_per_kb")]
    pub envelope_price_per_kb: u64,
    /// The bytes the envelope commits of one block may claim in all, taken
    /// in order of the amount burned.
    #[serde(default = "default_out_of_band_max_held_bytes")]
    pub envelope_max_claimed_bytes_per_block: u64,
    /// The P2P message a double-spend proof goes to the node in, sent on
    /// `node_p2p_address`. BCHN, Knuth and Flowee call it `dsproof-beta`
    /// (BCHN `NetMsgType::DSPROOF`); no node reports the name, so it is a
    /// setting for when it drops `-beta`.
    #[serde(default = "default_out_of_band_double_spend_proof_message")]
    pub double_spend_proof_message: String,
    /// Optional file for a dedicated relayer key, for a node that chooses to
    /// announce transactions for other miners. This is the opt-in relayer
    /// role: it signs the node's offers and the notes for other miners, and
    /// earns the relaying room those roles get. The node makes a new 32-byte
    /// secret key in this file on the first start with this path set, mode
    /// 600, and logs the share address that goes with it; an existing file
    /// must hold exactly 32 raw bytes, never a wallet key export or other text. That share
    /// address is where the key's work comes from: point a miner's `p2p=` at
    /// it so the key owns shares in the last week. It is never the miner's
    /// wallet key: sending from the node's own page signs a ticket in the
    /// miner's wallet and needs no key here. The key can spend shares of its
    /// own share address, so let only the node read the file (mode 600).
    /// Without it the node announces nothing for others and carries no
    /// offers.
    #[serde(default)]
    pub relayer_key_path: Option<String>,
    /// Announce another miner's payload with the relayer key, for free, when
    /// a miner with work asks, or when a public page visitor signs for it.
    /// That uses at most half of what the relayer key may lose in a week.
    /// Off without `relayer_key_path`.
    #[serde(default = "default_true")]
    pub relay_swap: bool,
    /// Announce anyone's payload that pays this many satoshis to
    /// `relay_address` in its own outputs. 0 is off.
    #[serde(default)]
    pub relay_price: u64,
    /// The address `relay_price` is paid to.
    #[serde(default)]
    pub relay_address: Option<String>,
}

impl OutOfBandConfig {
    /// What the preset stands for, with the values set by hand in place of
    /// its own.
    pub fn limits(&self) -> OutOfBandLimits {
        let preset = self.preset.limits();
        OutOfBandLimits {
            margin: self.margin.unwrap_or(preset.margin),
            max_payloads: self.max_payloads.unwrap_or(preset.max_payloads),
            max_check_ms: self.max_check_ms.unwrap_or(preset.max_check_ms),
        }
    }
}

fn default_true() -> bool {
    true
}

/// The lab's cap on held payloads, and on waiting payloads and those
/// without a verdict, each.
fn default_out_of_band_max_held_bytes() -> u64 {
    8_000_000
}

/// The lab's input cap.
fn default_out_of_band_max_inputs() -> usize {
    500
}

/// 1 sat per byte.
fn default_out_of_band_ordinary_fee_per_kb() -> u64 {
    1_000
}

/// 0xB10C's Bitcoin figure, not a BCH measurement.
fn default_out_of_band_round_trip_ms() -> u64 {
    115
}

fn default_out_of_band_bandwidth_mbit() -> u64 {
    100
}

fn default_out_of_band_hops() -> u32 {
    2
}

fn default_out_of_band_envelope_surcharge_percent() -> u32 {
    100
}

/// The ordinary fee: a commit pays for the bytes it claims once more.
fn default_out_of_band_envelope_price_per_kb() -> u64 {
    1_000
}

fn default_out_of_band_double_spend_proof_message() -> String {
    "dsproof-beta".to_string()
}

impl Default for OutOfBandConfig {
    fn default() -> Self {
        Self {
            preset: OutOfBandPreset::default(),
            zmqpubrawtx: None,
            check_on_submit_node: true,
            max_held_bytes: default_out_of_band_max_held_bytes(),
            max_waiting_bytes: default_out_of_band_max_held_bytes(),
            max_unchecked_bytes: default_out_of_band_max_held_bytes(),
            max_payloads: None,
            max_check_ms: None,
            max_inputs: default_out_of_band_max_inputs(),
            ordinary_fee_per_kb: default_out_of_band_ordinary_fee_per_kb(),
            round_trip_ms: default_out_of_band_round_trip_ms(),
            bandwidth_mbit: default_out_of_band_bandwidth_mbit(),
            hops: default_out_of_band_hops(),
            margin: None,
            envelope_surcharge_percent: default_out_of_band_envelope_surcharge_percent(),
            envelope_price_per_kb: default_out_of_band_envelope_price_per_kb(),
            envelope_max_claimed_bytes_per_block: default_out_of_band_max_held_bytes(),
            double_spend_proof_message: default_out_of_band_double_spend_proof_message(),
            relayer_key_path: None,
            relay_swap: true,
            relay_price: 0,
            relay_address: None,
        }
    }
}

/// Configuration for the no-PoW load-test simulation.
///
/// Only acted upon when a binary is built with the `sim` cargo feature; the
/// field is always present in `Config` so non-sim builds parse the same config
/// files without error.
/// See docs/simulation/load-test-plan.md.
#[derive(Debug, Deserialize, Clone)]
pub struct SimConfig {
    /// Master switch for this node's sim emitter / statistical block-find.
    #[serde(default)]
    pub enabled: bool,
    /// This node's payout identity (bitcoin address); should be distinct per node.
    pub miner_address: String,
    /// This node's share chain identity. Cannot be derived from `miner_address`
    /// -- different chain, different key -- so it is supplied separately.
    /// Falls back to `[stratum] miner_address` when omitted.
    #[serde(default)]
    pub share_address: Option<String>,
    /// Modeled hashrate Hᵢ in hashes/sec; sets the emission rate.
    pub hashrate: f64,
    /// Expected number of shares per bitcoin block (global; same on all nodes).
    pub block_to_share_ratio: u64,
    /// Per-node RNG seed for reproducible emission/block-find. Should differ per
    /// node so timelines decorrelate; omit for a nondeterministic seed. A cheap
    /// RNG is fine — this is a simulation, not entropy that guards funds.
    #[serde(default)]
    pub seed: Option<u64>,
    /// Artificial delay (milliseconds) applied to this node's outbound share
    /// announcements, modeling network latency. Over loopback, propagation is
    /// otherwise near-instant and the chain stays linear; a non-zero delay
    /// widens the window for concurrent emission, so uncles appear and uncle
    /// rate tracks this value. Default 0 (no delay).
    #[serde(default)]
    pub propagation_delay_ms: Option<u64>,
    /// Unix time (seconds) to use as the ASERT difficulty anchor instead of the
    /// genesis timestamp. The fixed regtest genesis is dated in the past, so the
    /// share chain is permanently "behind schedule" and ASERT stays floored at
    /// the easy clamp (the chain races, never reaching a steady rate). Setting
    /// this to ~launch time lets ASERT regulate around the 10s target. MUST be
    /// identical across all nodes (the harness writes one shared value) or their
    /// ASERT targets diverge and shares are rejected.
    #[serde(default)]
    pub asert_anchor_time: Option<u64>,
    /// Total network hashrate (hashes/sec) = sum over all nodes. Used to anchor
    /// the genesis difficulty at the steady-state value (`hashrate · 10s / 2^32`)
    /// so the chain starts regulated instead of climbing from the easy clamp for
    /// ~15-20 min. MUST be identical across nodes (it sets the genesis target,
    /// hence the genesis hash). Omit to keep the fixed genesis target.
    #[serde(default)]
    pub network_hashrate: Option<u64>,
    /// Sim-only override of the ASERT ideal block time (seconds). Smaller =
    /// more blocks per minute (time-compressed runs for faster data). MUST be
    /// identical across nodes (ASERT consensus). Omit for the default 10s.
    #[serde(default)]
    pub ideal_block_time_secs: Option<u32>,
    /// Bitcoin Cash: this node's miner wants shares this many times the
    /// minimum's work, as a big miner's node gives it: it mines at that
    /// multiple within the share's band cap and records the rest as its
    /// wanted target. Omit to mine at the minimum.
    #[serde(default)]
    pub share_multiple: Option<u32>,
    /// With `share_multiple`, mine at that multiple even past the band cap,
    /// so peers can be seen refusing the shares.
    #[serde(default)]
    pub share_multiple_ignores_cap: bool,
    /// Bitcoin Cash: on a job at the minimum, pace proofs by the job's weak
    /// target and send those short of the share target to the node as weak
    /// shares, as a real miner capped at the weak difficulty does. Off by
    /// default, so other sim runs keep pacing by the share target.
    #[serde(default)]
    pub weak_shares: bool,
    /// Bitcoin Cash: with `weak_shares`, every job this node's miner mines at
    /// the minimum wants a target twice as easy as its weak target, never
    /// easier than the chain's ceiling, so its weak shares ask for an easier
    /// one whatever the node's default would ask. For the end-to-end check of
    /// the weak shares that ask; off by default, so the miner wants its bits.
    #[serde(default)]
    pub weak_asks: bool,
    /// Bitcoin Cash: of the share blocks this node broadcasts that carry weak
    /// shares, every this many goes out with its first weak share's coinbase
    /// value one satoshi higher, as a peer serving an altered copy of an
    /// honest share would. Such a copy goes whole, not with its weak shares
    /// listed by hash, which would name the honest ones. The node's store
    /// and its answers to block requests stay honest. For the end-to-end
    /// check of the weak-share commitment; omit to broadcast every share as
    /// stored.
    #[serde(default)]
    pub alter_weak_copy_every: Option<u64>,
    /// Bitcoin Cash: carry only this node's own weak shares in the shares it
    /// builds, as a node in a coalition refusing to carry others' weak shares
    /// would. It still checks, stores and relays them. For the end-to-end
    /// check of `WEAK_DEPTH` against a refusing coalition.
    #[serde(default)]
    pub carry_only_own_weak_shares: bool,
    /// Bitcoin Cash: model this many miners on the node instead of one. Every
    /// proof is found by one of them, picked at random, each with its own
    /// payout address and share owner, so a small swarm fills the window with
    /// hundreds of payees: for end-to-end runs of the level draw, the hybrid
    /// split and the payout tree. Their keys do not exist, so what they are
    /// paid on regtest cannot be spent. Omit for the node's one miner.
    #[serde(default)]
    pub virtual_miners: Option<u32>,
}

/// Config for p2poolv2 nodes
///
/// The network config switches to defaults if not provided. This is
/// the case for standalone PPLNS pools like Hydrapool.
#[derive(Debug, Deserialize, Clone)]
#[allow(dead_code)]
pub struct Config {
    #[serde(default)]
    pub network: NetworkConfig,
    pub store: StoreConfig,
    pub stratum: StratumConfig,
    pub bitcoinrpc: BitcoinRpcConfig,
    /// Extra BCHN nodes every found block also goes to, beside the node in
    /// `[bitcoinrpc]`, each as a `[[submit_nodes]]` table with `url`,
    /// `username` and `password`. Optional and empty by default. A block
    /// then does not depend on one node or one connection.
    #[serde(default)]
    pub submit_nodes: Vec<BitcoinRpcConfig>,
    pub logging: LoggingConfig,
    pub api: ApiConfig,
    #[serde(default)]
    pub electrum: ElectrumConfig,
    #[serde(default)]
    pub out_of_band: OutOfBandConfig,
    /// The config still sets [`RETIRED_SV2_BACKWARD_COMPATIBLE_KEY`], in the
    /// file or as `P2POOL_STRATUM__SV2_BACKWARD_COMPATIBLE`. It is ignored,
    /// and the node warns at start. Set by [`Config::load`].
    #[serde(skip)]
    pub ignored_sv2_backward_compatible: bool,
}

#[allow(dead_code)]
impl Config {
    /// Load the configuration file at `path`, with environment overrides
    /// spelled `P2POOL_<SECTION>__<KEY>`, for example `P2POOL_API__PORT`.
    ///
    /// On Bitcoin Cash, `stratum.network` is replaced by the network implied
    /// by `bitcoin_cash_network` (see [`BitcoinCashNetwork::legacy_network`]).
    /// The P2P protocol id and every difficulty calculation read that field,
    /// so two Bitcoin Cash nodes on the same network must not disagree on it
    /// because one left a Bitcoin value such as `signet` in its file.
    ///
    /// `[[submit_nodes]]` with light templates is refused (see
    /// [`Config::validate_submit_nodes`]), and so are Tor settings with no
    /// Tor proxy to dial through (see [`Config::validate_tor_proxy`]).
    ///
    /// A config that still sets `bch_share_chain`, in the file or as
    /// `P2POOL_STRATUM__BCH_SHARE_CHAIN`, is refused: the main and mini
    /// Bitcoin Cash share chains merged into one (see
    /// [`REMOVED_BCH_SHARE_CHAIN_KEY`]), and neither value means what it
    /// meant before.
    ///
    /// A config that still sets `sv2_backward_compatible` is not refused: the
    /// key is ignored and marked ([`Self::ignored_sv2_backward_compatible`])
    /// for the warning the node logs at start
    /// ([`RETIRED_SV2_BACKWARD_COMPATIBLE_KEY`]).
    pub fn load(path: &str) -> Result<Self, config::ConfigError> {
        let built = config::Config::builder()
            .add_source(config::File::with_name(path))
            // Nesting uses `__` so that a single `_` stays part of a field name.
            // With a single-underscore separator, P2POOL_STORE_PPLNS_TTL_DAYS
            // addresses store.pplns.ttl.days, which does not exist, and the
            // override is silently discarded. See the env_override tests.
            .add_source(
                config::Environment::with_prefix("P2POOL")
                    .prefix_separator("_")
                    .separator("__"),
            )
            .build()?;
        let network_given = built.get_string("stratum.network").is_ok();
        if built
            .get::<config::Value>(&format!("stratum.{REMOVED_BCH_SHARE_CHAIN_KEY}"))
            .is_ok()
        {
            return Err(config::ConfigError::Message(format!(
                "[stratum] {REMOVED_BCH_SHARE_CHAIN_KEY} is no longer a setting: the main and mini \
                 Bitcoin Cash share chains merged into one share chain, which keeps the mini \
                 chain's anchor, ceiling and genesis. Remove {REMOVED_BCH_SHARE_CHAIN_KEY} from \
                 the config (and P2POOL_STRATUM__BCH_SHARE_CHAIN from the environment), and \
                 start on a fresh store."
            )));
        }
        let ignored_sv2_backward_compatible = built
            .get::<config::Value>(&format!("stratum.{RETIRED_SV2_BACKWARD_COMPATIBLE_KEY}"))
            .is_ok();
        let mut loaded: Self = built.try_deserialize()?;
        loaded.ignored_sv2_backward_compatible = ignored_sv2_backward_compatible;
        if loaded.stratum.chain == Chain::Bitcoin && !network_given {
            return Err(config::ConfigError::Message(
                "[stratum] network is required with chain = \"bitcoin\": \"main\", \
                 \"testnet4\" or \"signet\". A Bitcoin Cash node sets chain = \
                 \"bitcoin-cash\" and bitcoin_cash_network instead."
                    .to_string(),
            ));
        }
        loaded.validate_submit_nodes()?;
        loaded.validate_tor_proxy()?;
        loaded.validate_freedom_names_dns()?;
        loaded.validate_trusted_share()?;
        loaded.validate_api_port()?;
        loaded.validate_api_auth()?;
        loaded.validate_max_requests_per_second()?;
        loaded.validate_stratum_difficulties()?;
        Ok(loaded.with_bitcoin_cash_network_derived())
    }

    /// Return the resolved trusted shares (release built-in plus any
    /// operator-configured `[network] trusted_share`).
    pub fn trusted_shares(&self) -> Result<Vec<TrustedShare>, ConfigError> {
        resolve_trusted_shares(
            self.stratum.chain,
            self.stratum.bitcoin_cash_network,
            self.network.trusted_share.as_deref(),
        )
    }

    /// Refuse an invalid or conflicting `[network] trusted_share` setting.
    fn validate_trusted_share(&self) -> Result<(), config::ConfigError> {
        self.trusted_shares().map(|_| ()).map_err(|error| {
            config::ConfigError::Message(format!("[network] trusted_share: {}", error.message))
        })
    }

    /// Refuse a `[network] freedom_names_dns` that is not `ip:port`, port 0
    /// included.
    fn validate_freedom_names_dns(&self) -> Result<(), config::ConfigError> {
        let Some(server) = &self.network.freedom_names_dns else {
            return Ok(());
        };
        match server.parse::<SocketAddr>() {
            Ok(address) if address.port() != 0 => Ok(()),
            _ => Err(config::ConfigError::Message(format!(
                "[network] freedom_names_dns \"{server}\" is not the ip:port of a DNS server, such as \"127.0.0.1:8053\""
            ))),
        }
    }

    /// Reject `api.port = 0`. Port 0 asks the OS for a random port on
    /// every start, which clients reading this config (the CLI,
    /// metrics scrapers) cannot find.
    fn validate_api_port(&self) -> Result<(), config::ConfigError> {
        if self.api.port == 0 {
            return Err(config::ConfigError::Message(
                "api.port must be non-zero".to_string(),
            ));
        }
        Ok(())
    }

    /// Reject empty or half-configured `[api]` credentials at config load,
    /// while still permitting `auth_user` + `auth_password` without
    /// `auth_token` so CLI and TUI client configs continue to load.
    fn validate_api_auth(&self) -> Result<(), config::ConfigError> {
        self.api
            .validate_auth(false)
            .map_err(config::ConfigError::Message)
    }

    /// Validate the stratum difficulty settings: all are non-zero,
    /// minimum is not above maximum, and start lies within minimum and
    /// maximum. An unset maximum is [`DEFAULT_MAXIMUM_DIFFICULTY`], the cap
    /// parsing fills in. `load` calls this; any other loader of a `Config`
    /// should call it too.
    pub fn validate_stratum_difficulties(&self) -> Result<(), config::ConfigError> {
        if self.stratum.start_difficulty == 0 {
            return Err(config::ConfigError::Message(
                "stratum.start_difficulty must be non-zero".to_string(),
            ));
        }
        if self.stratum.minimum_difficulty == 0 {
            return Err(config::ConfigError::Message(
                "stratum.minimum_difficulty must be non-zero".to_string(),
            ));
        }
        if self.stratum.maximum_difficulty == Some(0) {
            return Err(config::ConfigError::Message(
                "stratum.maximum_difficulty must be non-zero".to_string(),
            ));
        }
        let (maximum, maximum_name) = match self.stratum.maximum_difficulty {
            Some(maximum) => (maximum, "stratum.maximum_difficulty".to_string()),
            None => (
                DEFAULT_MAXIMUM_DIFFICULTY,
                format!("the default stratum.maximum_difficulty, {DEFAULT_MAXIMUM_DIFFICULTY}"),
            ),
        };
        if self.stratum.minimum_difficulty > maximum {
            return Err(config::ConfigError::Message(format!(
                "stratum.minimum_difficulty must not be above {maximum_name}"
            )));
        }
        if self.stratum.start_difficulty < self.stratum.minimum_difficulty {
            return Err(config::ConfigError::Message(
                "stratum.start_difficulty must not be below stratum.minimum_difficulty".to_string(),
            ));
        }
        if self.stratum.start_difficulty > maximum {
            return Err(config::ConfigError::Message(format!(
                "stratum.start_difficulty must not be above {maximum_name}"
            )));
        }
        Ok(())
    }

    /// Reject `network.max_requests_per_second = 0`. The per-peer rate
    /// limiter needs a positive rate and panics on the first peer
    /// connection otherwise.
    fn validate_max_requests_per_second(&self) -> Result<(), config::ConfigError> {
        if self.network.max_requests_per_second == 0 {
            return Err(config::ConfigError::Message(
                "network.max_requests_per_second must be non-zero".to_string(),
            ));
        }
        Ok(())
    }

    /// Refuse `[[submit_nodes]]` with `template_source = "rpc_light"`. A
    /// block found on a light template is sent as its header and coinbase,
    /// which only the node in `[bitcoinrpc]` can complete: it kept the
    /// template's transactions. That node relays the block to its peers.
    pub fn validate_submit_nodes(&self) -> Result<(), config::ConfigError> {
        if self.stratum.template_source == TemplateSource::RpcLight && !self.submit_nodes.is_empty()
        {
            return Err(config::ConfigError::Message(
                "[[submit_nodes]] cannot be used with template_source = \"rpc_light\": a block \
                 found on a light template can only be completed by the node in [bitcoinrpc]"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Refuse `[network] proxy_clearnet` without a `tor_proxy` to dial
    /// through, `"onion"` in `onlynet` with neither a `tor_proxy` nor
    /// `listen_onion`, whose onion service brings the default Tor SOCKS port
    /// (as `-listenonion` does for `-onlynet=onion`), `"i2p"` there without
    /// `i2p_sam`, `"yggdrasil"` there beside `proxy_clearnet`, and an
    /// `onlynet` that lists no network: the node could not dial what each of
    /// them names.
    pub fn validate_tor_proxy(&self) -> Result<(), config::ConfigError> {
        let network = &self.network;
        if network.proxy_clearnet && network.tor_proxy.is_none() {
            return Err(config::ConfigError::Message(
                "[network] proxy_clearnet needs tor_proxy, the Tor SOCKS5 proxy every dial goes \
                 through, for example tor_proxy = \"127.0.0.1:9050\""
                    .to_string(),
            ));
        }
        if network.tor_proxy.is_none()
            && !network.listen_onion
            && network
                .onlynet
                .as_ref()
                .is_some_and(|networks| networks.contains(&PeerNetwork::Onion))
        {
            return Err(config::ConfigError::Message(
                "[network] onlynet lists \"onion\", which needs tor_proxy, the Tor SOCKS5 proxy \
                 onion peers are dialed through, for example tor_proxy = \"127.0.0.1:9050\", or \
                 listen_onion, which dials them through the default Tor SOCKS port once the \
                 Tor control port has made this node an onion service"
                    .to_string(),
            ));
        }
        if network.i2p_sam.is_none()
            && network
                .onlynet
                .as_ref()
                .is_some_and(|networks| networks.contains(&PeerNetwork::I2p))
        {
            return Err(config::ConfigError::Message(
                "[network] onlynet lists \"i2p\", which needs i2p_sam, the SAM bridge of an I2P \
                 router that I2P peers are dialed through, for example i2p_sam = \
                 \"127.0.0.1:7656\""
                    .to_string(),
            ));
        }
        if network.proxy_clearnet
            && network
                .onlynet
                .as_ref()
                .is_some_and(|networks| networks.contains(&PeerNetwork::Yggdrasil))
        {
            return Err(config::ConfigError::Message(
                "[network] onlynet lists \"yggdrasil\", which proxy_clearnet rules out: such a \
                 node opens no connection but to Tor and the I2P router, and neither reaches \
                 Yggdrasil"
                    .to_string(),
            ));
        }
        if network.onlynet.as_ref().is_some_and(Vec::is_empty) {
            return Err(config::ConfigError::Message(
                "[network] onlynet lists no network: list \"ipv4\", \"ipv6\", \"onion\", \"i2p\" or \
                 \"yggdrasil\", or leave it out to dial every network the node can reach"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Set `stratum.network` from `bitcoin_cash_network` on a Bitcoin Cash
    /// node. Bitcoin configurations are returned unchanged.
    pub fn with_bitcoin_cash_network_derived(mut self) -> Self {
        self.stratum.network = self.stratum.effective_network();
        self
    }

    pub fn with_listen_address(mut self, listen_address: String) -> Self {
        self.network.listen_address = if listen_address.is_empty() {
            Vec::new()
        } else {
            vec![listen_address]
        };
        self
    }

    pub fn with_dial_peers(mut self, dial_peers: Vec<String>) -> Self {
        self.network.dial_peers = dial_peers;
        self
    }

    pub fn with_max_pending_incoming(mut self, max_pending_incoming: u32) -> Self {
        self.network.max_pending_incoming = max_pending_incoming;
        self
    }

    pub fn with_max_pending_outgoing(mut self, max_pending_outgoing: u32) -> Self {
        self.network.max_pending_outgoing = max_pending_outgoing;
        self
    }

    pub fn with_max_established_incoming(mut self, max_established_incoming: u32) -> Self {
        self.network.max_established_incoming = max_established_incoming;
        self
    }

    pub fn with_max_established_outgoing(mut self, max_established_outgoing: u32) -> Self {
        self.network.max_established_outgoing = max_established_outgoing;
        self
    }

    pub fn with_max_established_per_peer(mut self, max_established_per_peer: u32) -> Self {
        self.network.max_established_per_peer = max_established_per_peer;
        self
    }

    pub fn with_store_path(mut self, store_path: String) -> Self {
        self.store.path = store_path;
        self
    }

    pub fn with_pplns_ttl_days(mut self, days: u64) -> Self {
        self.store.pplns_ttl_days = days;
        self
    }

    pub fn with_stratum_hostname(mut self, stratum_hostname: String) -> Self {
        self.stratum.hostname = stratum_hostname;
        self
    }

    pub fn with_stratum_port(mut self, stratum_port: u16) -> Self {
        self.stratum.port = Some(stratum_port);
        self
    }

    pub fn with_stratum_solo_address(mut self, solo_address: String) -> Self {
        self.stratum.solo_address = Some(solo_address);
        self
    }

    pub fn with_stratum_zmqpubhashblock(mut self, zmqpubhashblock: String) -> Self {
        self.stratum.zmqpubhashblock = zmqpubhashblock;
        self
    }

    pub fn with_stratum_node_p2p_address(mut self, node_p2p_address: Option<String>) -> Self {
        self.stratum.node_p2p_address = node_p2p_address;
        self
    }

    pub fn with_stratum_bootstrap_address(mut self, bootstrap_address: String) -> Self {
        self.stratum.bootstrap_address = bootstrap_address;
        self
    }

    pub fn with_start_difficulty(mut self, start_difficulty: u64) -> Self {
        self.stratum.start_difficulty = start_difficulty;
        self
    }

    pub fn with_minimum_difficulty(mut self, minimum_difficulty: u64) -> Self {
        self.stratum.minimum_difficulty = minimum_difficulty;
        self
    }

    pub fn with_maximum_difficulty(mut self, maximum_difficulty: Option<u64>) -> Self {
        self.stratum.maximum_difficulty = maximum_difficulty;
        self
    }

    pub fn with_ignore_difficulty(mut self, ignore_difficulty: Option<bool>) -> Self {
        self.stratum.ignore_difficulty = ignore_difficulty;
        self
    }

    pub fn with_pool_signature(mut self, pool_signature: Option<String>) -> Self {
        self.stratum.pool_signature = pool_signature;
        self
    }

    pub fn with_bitcoinrpc_url(mut self, bitcoin_url: String) -> Self {
        self.bitcoinrpc.url = bitcoin_url;
        self
    }

    pub fn with_bitcoinrpc_username(mut self, bitcoin_username: String) -> Self {
        self.bitcoinrpc.username = bitcoin_username;
        self
    }

    pub fn with_bitcoinrpc_password(mut self, bitcoin_password: String) -> Self {
        self.bitcoinrpc.password = bitcoin_password;
        self
    }

    pub fn with_bitcoin_network(mut self, network: bitcoin::Network) -> Self {
        self.stratum.network = network;
        self
    }

    pub fn with_stats_dir(mut self, stats_dir: String) -> Self {
        self.logging.stats_dir = stats_dir;
        self
    }

    pub fn with_api_hostname(mut self, hostname: String) -> Self {
        self.api.hostname = hostname;
        self
    }

    pub fn with_api_port(mut self, port: u16) -> Self {
        self.api.port = port;
        self
    }

    pub fn with_api_auth_user(mut self, auth_user: Option<String>) -> Self {
        self.api.auth_user = auth_user;
        self
    }

    pub fn with_api_auth_token(mut self, auth_token: Option<String>) -> Self {
        self.api.auth_token = auth_token;
        self
    }

    pub fn with_electrum_enabled(mut self, enabled: bool) -> Self {
        self.electrum.enabled = enabled;
        self
    }

    pub fn with_electrum_hostname(mut self, hostname: String) -> Self {
        self.electrum.hostname = hostname;
        self
    }

    pub fn with_electrum_port(mut self, port: u16) -> Self {
        self.electrum.port = port;
        self
    }

    pub fn with_max_requests_per_second(mut self, max_requests_per_second: u64) -> Self {
        self.network.max_requests_per_second = max_requests_per_second;
        self
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod bitcoin_cash_donation_tests;

#[cfg(test)]
mod sv2_authority_tests;

#[cfg(test)]
mod template_provider_tests;

#[cfg(test)]
mod miner_address_tests;
