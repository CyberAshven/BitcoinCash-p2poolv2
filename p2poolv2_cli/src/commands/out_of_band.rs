// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Get a transaction mined that default relay refuses, from a machine that
//! runs no pool node (`docs/out-of-band/`).
//!
//! `sign-note` signs what announces it, offline. A note names the
//! transaction, the fee it pays and the last height it may be mined at,
//! signed with a share key that found shares in the last week. A node with
//! that key signs its own notes; this is for an owner who keeps the key off
//! the node. With `--private` it signs a request for another miner to
//! announce the transaction instead. Either goes to a node's `POST
//! /out_of_band`, or to pool nodes with `send`.
//!
//! `commit` prints the output that a commit transaction starts with, for a
//! sender who has no share key: the transaction in an envelope. `offers`
//! asks pool nodes what they announce for others, and at what price. `send`
//! brings the transaction to pool nodes, through Tor when it is given its
//! port.
//!
//! The share key is read as 32 raw bytes from a file or as 64 hex characters
//! from a hidden prompt, never from the command line, and is never generated
//! here.

use bitcoin::hex::FromHex;
use bitcoin::{BlockHash, NetworkKind, PrivateKey};
use clap::Subcommand;
use libp2p::{Multiaddr, PeerId};
use p2poolv2_lib::address::bch_share::BchShareAddress;
use p2poolv2_lib::config::{BitcoinCashNetwork, Chain, NetworkConfig};
use p2poolv2_lib::node::one_shot_sender::{
    NotTaken, Parcel, Patience, PoolRoute, ask_offer, nodes_through_tor, seed_nodes, send,
};
use p2poolv2_lib::out_of_band::envelope::{EnvelopeSettings, Note};
use p2poolv2_lib::out_of_band::note::{Claim, Purpose, SignedClaim};
use p2poolv2_lib::out_of_band::offer::SignedOffer;
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::rules::DEFAULT_MAX_INPUTS;
use p2poolv2_lib::shares::bch_genesis;
use p2poolv2_lib::shares::bch_trade::TradeKey;
use p2poolv2_wallet::payout_address::PayoutAddress;
use serde_json::{Value, json};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::task::JoinSet;

/// How long a node has to say what it does for others.
const OFFER_WAIT: Duration = Duration::from_secs(10);

/// The nodes that are to have a transaction that none of them announces.
const NODES: usize = 3;

/// The `out-of-band` subcommands.
#[derive(Subcommand, Debug)]
pub enum OutOfBandCommand {
    /// Print a signed note for a transaction, or for a package of them
    ///
    /// Hand it with the transactions to a node's `POST /out_of_band`, as
    /// `"note"`. It counts once the key owns shares of the last week.
    SignNote {
        /// Bitcoin Cash network: mainnet, chipnet, scalenet or regtest
        #[arg(short, long, value_parser = super::bch_share_address::parse_network)]
        network: BitcoinCashNetwork,
        /// Fee the transactions pay in all, in satoshis. If they pay less,
        /// the pool ignores the key's notes for a week
        #[arg(long)]
        fee: u64,
        /// Last height the transactions may be mined at, at most 1,000
        /// blocks ahead
        #[arg(long)]
        expiry: u32,
        /// Sign a request for another miner to announce them with their own
        /// key, so that the pool does not learn whose they are
        #[arg(long)]
        private: bool,
        /// Share chain genesis hash in hex. Defaults to the network's built-in
        /// Bitcoin Cash share chain genesis
        #[arg(long, value_name = "BLOCKHASH")]
        genesis: Option<BlockHash>,
        /// File holding the share key as 32 raw bytes. Prompts for 64 hex
        /// characters when omitted.
        #[arg(long, value_name = "FILE")]
        key_file: Option<PathBuf>,
        /// Signed transactions, in hex, parent first. Omit to read them from
        /// stdin, one a line: a large one does not fit a command line
        transactions: Vec<String>,
    },
    /// Print the output a commit transaction starts with, to send a
    /// transaction in an envelope
    ///
    /// The commit is an ordinary transaction whose first output has this
    /// script and burns at least what the pool's nodes ask. It names the
    /// transactions as they are signed now, and what it burns is gone. Bring
    /// the nodes the transactions with `send`.
    Commit {
        /// Last height the transactions may be mined at, at most 1,000
        /// blocks ahead
        #[arg(long)]
        expiry: u32,
        /// Signed transactions, as for `sign-note`
        transactions: Vec<String>,
    },
    /// Ask pool nodes what they announce for others, and at what price
    Offers {
        #[command(flatten)]
        way: Way,
    },
    /// Bring transactions to pool nodes
    ///
    /// Without `--note` and `--paid` they come in an envelope. Nodes ask for
    /// them once a block has the commit, and take them only until the next
    /// block: start this before you send the commit, and leave it running. Any
    /// node it tells can ask at once. So if somebody else can spend the same
    /// coins, as with some contracts, start it only when your wallet shows the
    /// commit in a block.
    Send {
        #[command(flatten)]
        way: Way,
        /// What `sign-note` printed as its note. A request, signed with
        /// `--private`, goes to one node after another until one of them
        /// announced the transactions
        #[arg(long)]
        note: Option<String>,
        /// The transactions pay the node to announce them (see `offers`).
        /// Takes the fee they pay the miner, in satoshis
        #[arg(
            long,
            value_name = "FEE",
            conflicts_with = "note",
            requires = "expiry",
            requires = "node"
        )]
        paid: Option<u64>,
        /// Last height the transactions may be mined at, with `--paid`
        #[arg(long, requires = "paid")]
        expiry: Option<u32>,
        /// Seconds to wait for a block with the commit of an envelope
        #[arg(long, default_value_t = 3_600)]
        wait: u64,
        /// Signed transactions, as for `sign-note`
        transactions: Vec<String>,
    },
}

/// The pool nodes to go to, and the way there.
#[derive(clap::Args, Debug)]
pub struct Way {
    /// Bitcoin Cash network: mainnet, chipnet, scalenet or regtest
    #[arg(short, long, value_parser = super::bch_share_address::parse_network)]
    network: BitcoinCashNetwork,
    /// Pool node to go to, such as /ip4/203.0.113.5/tcp/6884 or
    /// /onion3/<name>:6884. May be given more than once. When omitted, the
    /// pool's DNS seeds, and with --proxy also the nodes that announce an
    /// onion address on Nostr
    #[arg(long, value_name = "ADDRESS")]
    node: Vec<String>,
    /// SOCKS5 proxy to go through, for Tor 127.0.0.1:9050. Each node is then
    /// visited over a circuit of its own, and no name is looked up here.
    /// Without it the nodes see this machine's address
    #[arg(long, value_name = "HOST:PORT")]
    proxy: Option<String>,
}

/// Run an `out-of-band` subcommand and print its JSON.
pub async fn execute(command: &OutOfBandCommand) -> Result<(), Box<dyn Error>> {
    let printed = match command {
        OutOfBandCommand::SignNote {
            network,
            fee,
            expiry,
            private,
            genesis: genesis_override,
            key_file,
            transactions,
        } => {
            // The transactions first, so that a typo costs no key prompt.
            let payload = given_payload(transactions)?;
            let genesis_hash = match genesis_override {
                Some(hash) => *hash,
                None => genesis(*network)?,
            };
            let key = read_share_key(key_file.as_deref(), *network)?;
            let purpose = if *private {
                Purpose::Swap
            } else {
                Purpose::Note
            };
            sign_note(
                &payload,
                *fee,
                *expiry,
                purpose,
                &key,
                *network,
                genesis_hash,
            )?
        }
        OutOfBandCommand::Commit {
            expiry,
            transactions,
        } => commit(&given_payload(transactions)?, *expiry)?,
        OutOfBandCommand::Offers { way } => offers(way).await?,
        OutOfBandCommand::Send {
            way,
            note,
            paid,
            expiry,
            wait,
            transactions,
        } => {
            let payload = given_payload(transactions)?;
            let load = Load::new(&payload, note.as_deref(), paid.zip(*expiry), *wait)?;
            load.bring(way, &payload).await?
        }
    };
    println!("{}", serde_json::to_string_pretty(&printed)?);
    Ok(())
}

/// The payload of the transactions given on the command line, or on stdin.
fn given_payload(transactions: &[String]) -> Result<Payload, Box<dyn Error>> {
    if transactions.is_empty() {
        read_payload(std::io::read_to_string(std::io::stdin())?.lines())
    } else {
        read_payload(transactions.iter().map(String::as_str))
    }
}

/// The payload of these transactions, in hex, parent first. Empty lines are
/// left out.
fn read_payload<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Payload, Box<dyn Error>> {
    let raw = lines
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(hex::decode)
        .collect::<Result<Vec<Vec<u8>>, _>>()
        .map_err(|error| format!("a transaction is not hex: {error}"))?;
    Ok(Payload::from_raw(&raw)?)
}

/// How the Bitcoin Cash network chooses a Bitcoin private key encoding.
fn network_kind(network: BitcoinCashNetwork) -> NetworkKind {
    match network {
        BitcoinCashNetwork::Mainnet => NetworkKind::Main,
        BitcoinCashNetwork::Chipnet
        | BitcoinCashNetwork::Regtest
        | BitcoinCashNetwork::Scalenet => NetworkKind::Test,
    }
}

/// A share key from `file` as 32 raw bytes, or from a hidden prompt as 64
/// hex characters. Never a wallet export, and never generated here.
fn read_share_key(
    file: Option<&Path>,
    network: BitcoinCashNetwork,
) -> Result<TradeKey, Box<dyn Error>> {
    let secret = match file {
        Some(path) => {
            let bytes = std::fs::read(path)?;
            <[u8; 32]>::try_from(bytes.as_slice())
                .map_err(|_| "the share key file must hold exactly 32 raw bytes")?
        }
        None => {
            let text = rpassword::prompt_password("Share key (64 hex characters): ")?;
            parse_hex_key(&text)?
        }
    };
    let chosen = PrivateKey::from_slice(&secret, network_kind(network))
        .map_err(|_| "the share key is not a valid secp256k1 key")?;
    Ok(TradeKey::new(chosen))
}

/// A 32-byte share key from 64 hex characters.
fn parse_hex_key(text: &str) -> Result<[u8; 32], Box<dyn Error>> {
    Ok(<[u8; 32]>::from_hex(text.trim()).map_err(|_| "the share key is not 32 bytes of hex")?)
}

/// The hash of the first share on the share chain of `network`.
fn genesis(network: BitcoinCashNetwork) -> Result<BlockHash, Box<dyn Error>> {
    let genesis = bch_genesis::build(network.share_network());
    Ok(genesis.map_err(|error| error.to_string())?.block_hash())
}

fn sign_note(
    payload: &Payload,
    fee: u64,
    expiry: u32,
    purpose: Purpose,
    key: &TradeKey,
    network: BitcoinCashNetwork,
    genesis: BlockHash,
) -> Result<Value, Box<dyn Error>> {
    let claim = Claim {
        id: payload.id(),
        fee,
        size: u32::try_from(payload.size())?,
        expiry,
    };
    let note = claim.sign(purpose, key, network, genesis)?;
    let share_address = BchShareAddress::new(network.share_network(), key.pubkey_hash());
    Ok(json!({
        "id": claim.id.to_string(),
        "size": claim.size,
        "fee": claim.fee,
        "expiry": claim.expiry,
        "private": purpose == Purpose::Swap,
        "genesis": genesis.to_string(),
        "share_address": share_address.encode(),
        "note": note.to_hex(),
    }))
}

/// The first output of the commit that announces `payload` in an envelope. An
/// error for one that nodes take in no envelope: its price would be gone all
/// the same.
fn commit(payload: &Payload, expiry: u32) -> Result<Value, Box<dyn Error>> {
    let envelope = EnvelopeSettings::default();
    let (inputs, size) = (payload.input_count(), payload.size());
    if inputs > DEFAULT_MAX_INPUTS {
        return Err(format!("nodes take {DEFAULT_MAX_INPUTS} inputs, not {inputs}").into());
    }
    let most = envelope.max_claimed_bytes_per_block;
    if size > most {
        return Err(format!("nodes take {most} bytes in envelopes a block, not {size}").into());
    }
    let note = Note {
        id: payload.id(),
        size: u32::try_from(payload.size())?,
        expiry,
    };
    Ok(json!({
        "id": note.id.to_string(),
        "size": note.size,
        "expiry": note.expiry,
        "script": note.script().to_hex_string(),
        // Each node sets its own; its `POST /out_of_band/quote` says it.
        "usual_burn_sats": envelope.price(size),
    }))
}

impl Way {
    fn route(&self) -> Result<PoolRoute, Box<dyn Error>> {
        Ok(PoolRoute {
            network: self.network.legacy_network(),
            bitcoin_cash_network: self.network,
            chain: Chain::BitcoinCash,
            genesis_hash: genesis(self.network)?,
            proxy: self.proxy.clone(),
        })
    }

    /// The nodes to go to, enough of them for `visits`.
    async fn nodes(&self, visits: usize) -> Result<Vec<Multiaddr>, Box<dyn Error>> {
        if self.node.is_empty() {
            let found = match &self.proxy {
                Some(proxy) => {
                    let relays = NetworkConfig::default().nostr_relays;
                    let genesis = genesis(self.network)?;
                    nodes_through_tor(self.network, genesis, relays, proxy, visits).await
                }
                None => seed_nodes(self.network).await,
            };
            if found.is_empty() {
                return Err("no pool node found: give one with --node".into());
            }
            return Ok(found);
        }
        self.node
            .iter()
            .map(|node| {
                node.parse()
                    .map_err(|error| format!("{node} is no address of a node: {error}").into())
            })
            .collect()
    }
}

/// What each node says it does for others.
async fn offers(way: &Way) -> Result<Value, Box<dyn Error>> {
    let route = way.route()?;
    let patience = Patience {
        request: OFFER_WAIT,
        ..Patience::default()
    };
    let mut visits = JoinSet::new();
    for node in way.nodes(1).await? {
        let route = route.clone();
        visits.spawn(async move {
            let offer = ask_offer(&route, &node, patience).await;
            (node, offer)
        });
    }
    let offers = visits.join_all().await;
    Ok(offers
        .into_iter()
        .map(|(node, offer)| offer_line(node, offer, way.network))
        .collect())
}

/// One node's line of [`offers`]. One with an offer is printed with its own
/// id, so that a visit there meets no other node behind the same seed's name.
fn offer_line(
    node: Multiaddr,
    offer: Result<Option<(PeerId, SignedOffer)>, NotTaken>,
    network: BitcoinCashNetwork,
) -> Value {
    let (peer, signed) = match offer {
        Ok(Some(offer)) => offer,
        Ok(None) => return json!({"node": node, "announces": false}),
        Err(why) => return json!({"node": node, "error": why.to_string()}),
    };
    let node = node.with_p2p(peer).unwrap_or_else(|node| node);
    let price = signed.offer.price.as_ref().map(|price| {
        let address = PayoutAddress::from_script(&price.script, network.legacy_network())
            .ok()
            .and_then(|address| address.cashaddr(network.share_network()));
        json!({"sats": price.sats, "address": address})
    });
    let key = BchShareAddress::new(network.share_network(), signed.key_hash());
    json!({
        "node": node,
        "announces": !signed.offer.is_empty(),
        "share_address": key.encode(),
        "for_miners": signed.offer.swaps,
        "for_pay": price,
    })
}

/// A payload on its way to the pool.
struct Load {
    parcel: Parcel,
    /// How many nodes are to have it.
    wanted: usize,
    patience: Patience,
}

impl Load {
    /// `payload` with its `note`, as `paid` for with a fee and an expiry, or
    /// in an envelope whose commit is mined within `wait` seconds.
    fn new(
        payload: &Payload,
        note: Option<&str>,
        paid: Option<(u64, u32)>,
        wait: u64,
    ) -> Result<Self, Box<dyn Error>> {
        let bytes = payload.bytes();
        let size = u32::try_from(payload.size())?;
        let patience = Patience::default();
        // One node after another, each with the time it may take.
        let to_one = |parcel: Parcel| Self {
            parcel,
            wanted: 1,
            patience: Patience {
                delivery: 3 * (patience.greeting + patience.request + patience.announce),
                ..patience
            },
        };
        if let Some((fee, expiry)) = paid {
            let claim = Claim {
                id: payload.id(),
                fee,
                size,
                expiry,
            };
            return Ok(to_one(Parcel::for_pay(bytes, claim)));
        }
        if let Some(note) = note {
            let note =
                SignedClaim::from_hex(note).map_err(|error| format!("the note is {error}"))?;
            if (note.claim.id, note.claim.size) != (payload.id(), size) {
                return Err("the note is for other transactions".into());
            }
            return Ok(match note.purpose {
                Purpose::Swap => to_one(Parcel::with_request(bytes, note)),
                Purpose::Note => Self {
                    parcel: Parcel::with_note(bytes, note),
                    wanted: NODES,
                    patience,
                },
            });
        }
        let wait = Duration::from_secs(wait);
        Ok(Self {
            parcel: Parcel::of_envelope(payload.id(), bytes),
            wanted: NODES,
            patience: Patience {
                request: patience.request.max(wait),
                delivery: patience.delivery.max(wait),
                ..patience
            },
        })
    }

    /// Bring it, and tell what came of each visit. An error when no node
    /// took it.
    async fn bring(&self, way: &Way, payload: &Payload) -> Result<Value, Box<dyn Error>> {
        let nodes = way.nodes(2 * self.wanted).await?;
        let wanted = self.wanted.min(nodes.len());
        let visits = send(&self.parcel, &way.route()?, nodes, wanted, self.patience).await;
        let nodes: Vec<Value> = visits
            .iter()
            .map(|(node, taken)| match taken {
                Ok(()) => json!({"node": node.to_string(), "taken": true}),
                Err(why) => {
                    json!({"node": node.to_string(), "taken": false, "reason": why.to_string()})
                }
            })
            .collect();
        let printed = json!({"id": payload.id().to_string(), "nodes": nodes});
        if visits.iter().any(|(_, taken)| taken.is_ok()) {
            Ok(printed)
        } else {
            Err(format!("no node took it: {printed}").into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::consensus::encode::serialize_hex;
    use bitcoin::hashes::Hash;
    use bitcoin::{
        Amount, NetworkKind, OutPoint, PrivateKey, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
        Txid, Witness, absolute, transaction,
    };
    use p2poolv2_lib::out_of_band::offer::{Offer, Price};

    fn key() -> TradeKey {
        TradeKey::new(PrivateKey::from_slice(&[0x5e; 32], NetworkKind::Test).unwrap())
    }

    #[test]
    fn a_share_key_file_is_32_raw_bytes_and_a_prompt_is_hex() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share.key");
        std::fs::write(&path, [0x5e; 32]).unwrap();
        let from_file = read_share_key(Some(&path), BitcoinCashNetwork::Chipnet).unwrap();
        assert_eq!(from_file.pubkey_hash(), key().pubkey_hash());

        // Any other length, or a text key export, is refused.
        std::fs::write(&path, b"not a 32-byte key").unwrap();
        assert!(read_share_key(Some(&path), BitcoinCashNetwork::Chipnet).is_err());
        assert_eq!(parse_hex_key(&"5e".repeat(32)).unwrap(), [0x5e; 32]);
        assert!(parse_hex_key("5e").is_err());
    }

    fn transaction(spends: OutPoint) -> Transaction {
        Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: spends,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(1_000),
                script_pubkey: key().p2pkh_script(),
            }],
        }
    }

    /// The printed note is for the transactions given, and holds on the
    /// share chain of its network alone.
    #[test]
    fn a_note_names_the_transactions_and_its_network() {
        let parent = transaction(OutPoint::new(Txid::from_byte_array([7; 32]), 0));
        let child = transaction(OutPoint::new(parent.compute_txid(), 0));
        let stdin = format!("{}\n{}\n\n", serialize_hex(&parent), serialize_hex(&child));
        let payload = read_payload(stdin.lines()).unwrap();
        assert_eq!(payload.transactions(), [parent, child]);

        let chipnet_genesis = genesis(BitcoinCashNetwork::Chipnet).unwrap();
        let sign = |purpose| {
            let network = BitcoinCashNetwork::Chipnet;
            sign_note(
                &payload,
                5_000,
                332_600,
                purpose,
                &key(),
                network,
                chipnet_genesis,
            )
            .unwrap()
        };
        let printed = sign(Purpose::Note);
        let note = SignedClaim::from_hex(printed["note"].as_str().unwrap()).unwrap();
        assert_eq!(
            note.claim,
            Claim {
                id: payload.id(),
                fee: 5_000,
                size: payload.size() as u32,
                expiry: 332_600,
            }
        );
        assert_eq!(printed["id"], payload.id().to_string());
        assert_eq!(printed["genesis"], chipnet_genesis.to_string());
        assert!(
            printed["share_address"]
                .as_str()
                .unwrap()
                .starts_with("tp2pool:q")
        );
        assert!(note.is_signed(BitcoinCashNetwork::Chipnet, chipnet_genesis));
        assert!(!note.is_signed(BitcoinCashNetwork::Mainnet, chipnet_genesis));
        let other_genesis = BlockHash::from_byte_array([0x42; 32]);
        assert!(!note.is_signed(BitcoinCashNetwork::Chipnet, other_genesis));
        assert_eq!(note.purpose, Purpose::Note);
        assert_eq!(printed["private"], false);

        // A custom genesis override binds the note to that fork only.
        let custom = sign_note(
            &payload,
            5_000,
            332_600,
            Purpose::Note,
            &key(),
            BitcoinCashNetwork::Chipnet,
            other_genesis,
        )
        .unwrap();
        let custom_note = SignedClaim::from_hex(custom["note"].as_str().unwrap()).unwrap();
        assert!(custom_note.is_signed(BitcoinCashNetwork::Chipnet, other_genesis));
        assert!(!custom_note.is_signed(BitcoinCashNetwork::Chipnet, chipnet_genesis));
        assert_eq!(custom["genesis"], other_genesis.to_string());

        // The same claim, signed as a request, is no note.
        let printed = sign(Purpose::Swap);
        let request = SignedClaim::from_hex(printed["note"].as_str().unwrap()).unwrap();
        assert_eq!(
            (request.claim, request.purpose),
            (note.claim, Purpose::Swap)
        );
        assert_eq!(printed["private"], true);
    }

    fn payload() -> Payload {
        let coin = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        Payload::from_transactions(vec![transaction(coin)]).unwrap()
    }

    /// Nodes read the printed output back as the commit of these
    /// transactions.
    #[test]
    fn a_commit_names_the_transactions() {
        let payload = payload();
        let printed = commit(&payload, 332_600).unwrap();
        let script = ScriptBuf::from_hex(printed["script"].as_str().unwrap()).unwrap();
        let note = Note::read(&script).unwrap();
        assert_eq!(note.id, payload.id());
        assert_eq!(u64::from(note.size), payload.size());
        assert_eq!(note.expiry, 332_600);
        assert_eq!(printed["usual_burn_sats"], payload.size());
    }

    /// A transaction of `size` bytes that spends a coin of its own for each
    /// `seed`.
    fn transaction_of(seed: u8, size: usize) -> Transaction {
        let mut large = transaction(OutPoint::new(Txid::from_byte_array([seed; 32]), 0));
        large.output[0].script_pubkey = ScriptBuf::from_bytes(vec![0x6a; size]);
        let excess = large.total_size() - size;
        large.output[0].script_pubkey = ScriptBuf::from_bytes(vec![0x6a; size - excess]);
        large
    }

    fn commit_for(transactions: Vec<Transaction>) -> Result<Value, Box<dyn Error>> {
        commit(&Payload::from_transactions(transactions).unwrap(), 332_600)
    }

    fn with_inputs(count: u32) -> Transaction {
        let coin = |vout| OutPoint::new(Txid::from_byte_array([7; 32]), vout);
        let input = (0..count).flat_map(|vout| transaction(coin(vout)).input);
        Transaction {
            input: input.collect(),
            ..transaction(coin(0))
        }
    }

    #[test]
    fn a_commit_names_as_many_inputs_as_nodes_take() {
        assert!(commit_for(vec![with_inputs(500)]).is_ok());
    }

    #[test]
    fn nothing_is_burned_for_an_input_more_than_nodes_take() {
        let error = commit_for(vec![with_inputs(501)]).unwrap_err();
        assert_eq!(error.to_string(), "nodes take 500 inputs, not 501");
    }

    #[test]
    fn a_commit_names_as_many_bytes_as_nodes_take() {
        let full = (0..8).map(|seed| transaction_of(seed, 1_000_000));
        assert!(commit_for(full.collect()).is_ok());
    }

    #[test]
    fn nothing_is_burned_for_a_byte_more_than_nodes_take() {
        let full = (0..7).map(|seed| transaction_of(seed, 1_000_000));
        let rest = [transaction_of(7, 500_000), transaction_of(8, 500_001)];
        let error = commit_for(full.chain(rest).collect()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "nodes take 8000000 bytes in envelopes a block, not 8000001"
        );
    }

    /// Without a note or a payment the transactions came in an envelope,
    /// which several nodes are to have. One that a node announces with its
    /// own key goes to one node.
    #[test]
    fn what_is_sent_goes_to_as_many_nodes_as_it_needs() {
        let payload = payload();
        let hex = |purpose| {
            let network = BitcoinCashNetwork::Chipnet;
            let genesis = genesis(network).unwrap();
            let printed =
                sign_note(&payload, 5_000, 332_600, purpose, &key(), network, genesis).unwrap();
            printed["note"].as_str().unwrap().to_string()
        };
        let wanted = |note: Option<String>, paid| {
            let load = Load::new(&payload, note.as_deref(), paid, 3_600).unwrap();
            (load.wanted, load.patience.request.as_secs())
        };
        assert_eq!(wanted(None, None), (NODES, 3_600));
        assert_eq!(wanted(Some(hex(Purpose::Note)), None), (NODES, 60));
        assert_eq!(wanted(Some(hex(Purpose::Swap)), None), (1, 60));
        assert_eq!(wanted(None, Some((5_000, 332_600))), (1, 60));

        let coin = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let other = Payload::from_transactions(vec![transaction(coin)]).unwrap();
        let note = hex(Purpose::Note);
        assert!(Load::new(&other, Some(&note), None, 0).is_err());
        assert!(Load::new(&payload, Some("00"), None, 0).is_err());
    }

    /// A node to go to must have an address, and a network without seeds
    /// needs one.
    #[tokio::test]
    async fn nodes_are_named_or_found_by_the_seeds() {
        let way = |node: &[&str], proxy: Option<&str>| Way {
            network: BitcoinCashNetwork::Chipnet,
            node: node.iter().map(ToString::to_string).collect(),
            proxy: proxy.map(str::to_string),
        };
        let given = way(&["/ip4/203.0.113.5/tcp/6884"], None);
        assert_eq!(given.nodes(6).await.unwrap().len(), 1);
        assert!(way(&["203.0.113.5:6884"], None).nodes(6).await.is_err());
        // No proxy listens there, so no relay names a node. A seed's name
        // leads to another node each time.
        let through_tor = way(&[], Some("127.0.0.1:1"));
        assert_eq!(through_tor.nodes(6).await.unwrap().len(), 6);
        let no_seeds = Way {
            network: BitcoinCashNetwork::Regtest,
            ..through_tor
        };
        assert!(no_seeds.nodes(6).await.is_err());
    }

    /// What a node does for others is printed with the address it is paid
    /// at.
    #[test]
    fn an_offer_is_printed_with_its_address() {
        let network = BitcoinCashNetwork::Chipnet;
        let node = "/ip4/203.0.113.5/tcp/6884";
        let line = |offer| offer_line(node.parse().unwrap(), offer, network);
        assert_eq!(line(Ok(None)), json!({"node": node, "announces": false}));
        assert_eq!(line(Err(NotTaken::HungUp))["error"], "it hung up");
        let offer = Offer {
            swaps: false,
            price: Some(Price {
                sats: 20_000,
                script: key().p2pkh_script(),
            }),
        };
        let genesis = genesis(network).unwrap();
        let peer = PeerId::random();
        let signed = offer.sign(&key(), genesis, &peer).unwrap();
        let printed = line(Ok(Some((peer, signed))));
        assert_eq!(printed["node"], format!("{node}/p2p/{peer}"));
        assert_eq!(
            (&printed["announces"], &printed["for_miners"]),
            (&json!(true), &json!(false))
        );
        assert_eq!(printed["for_pay"]["sats"], 20_000);
        let address = printed["for_pay"]["address"].as_str().unwrap();
        assert!(address.starts_with("bchtest:q"), "{address}");
    }

    #[test]
    fn what_is_no_transaction_is_refused() {
        assert!(read_payload(["zz"].into_iter()).is_err());
        assert!(read_payload(["00"].into_iter()).is_err());
        assert!(read_payload(std::iter::empty()).is_err());
    }
}
