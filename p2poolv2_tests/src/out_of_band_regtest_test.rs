// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The out-of-band service against a real regtest node.
//!
//! The node refuses a transaction with a 1,000-byte data output from its
//! mempool, as on mainnet. Handed to the out-of-band service, the same transaction is
//! looked up, checked by a block proposal, priced and put in the template,
//! and the block built on that template is accepted. A held transaction
//! whose coin the node's mempool then sees spent is dropped with clean jobs.
//!
//! An envelope's commit, a standard transaction, is mined, and the bytes it
//! names are taken only once it is in the tip.
//!
//! Two pool nodes on the regtest node trade a note and an envelope's bytes
//! over the real P2P stack, and each payload is mined in the other's block.
//!
//! The node must refuse non-standard transactions (BCHN's
//! `-acceptnonstdtxn=0`). The tests need a regtest node and are ignored by
//! default; run them as the payout tree tests are run:
//!
//! ```text
//! P2POOL_TEST_NODE_RPC_URL=http://127.0.0.1:18443 \
//! P2POOL_TEST_NODE_RPC_USER=user P2POOL_TEST_NODE_RPC_PASSWORD=password \
//! cargo nextest run -p p2poolv2_tests --run-ignored only -E 'test(node_regtest)' -j 1
//! ```
//!
//! The double-spend proof test needs BCHN listening for peers too, and its
//! P2P address in `P2POOL_TEST_NODE_P2P_ADDRESS`, such as `127.0.0.1:18444`:
//! it sends the proof as a peer and asks `getdsproof` whether the node took
//! it. Run it with `-E 'test(dsproof_regtest)'`.

use crate::out_of_band_notes_test::{PoolNode, notes_network, share_chain};
use crate::payout_tree_regtest_test::{
    NextBlock, burn_script, call, coinbase, mine, next_block, regtest_node, submit_block,
};
use base64::prelude::{BASE64_STANDARD, Engine};
use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version as BlockVersion};
use bitcoin::blockdata::opcodes::all::{OP_DROP, OP_RETURN};
use bitcoin::blockdata::opcodes::{OP_FALSE, OP_TRUE};
use bitcoin::consensus::Encodable;
use bitcoin::consensus::encode::{serialize, serialize_hex};
use bitcoin::hashes::{Hash, sha256d};
use bitcoin::hex::DisplayHex;
use bitcoin::script::{Builder, PushBytesBuf};
use bitcoin::secp256k1::{Message, Secp256k1};
use bitcoin::sign_message::{MessageSignature, signed_msg_hash};
use bitcoin::transaction::Version;
use bitcoin::{
    Amount, Block, BlockHash, CompactTarget, Network, NetworkKind, OutPoint, PrivateKey, ScriptBuf,
    Sequence, Transaction, TxIn, TxMerkleNode, TxOut, Txid, Witness,
};
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient, BitcoindRpcError};
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::bar::{BarSettings, Route};
use p2poolv2_lib::out_of_band::envelope::{EnvelopeSettings, Note, draw_key};
use p2poolv2_lib::out_of_band::held::DEFAULT_MAX_HELD_BYTES;
use p2poolv2_lib::out_of_band::kept::{DEFAULT_MAX_UNCHECKED_BYTES, DEFAULT_MAX_WAITING_BYTES};
use p2poolv2_lib::out_of_band::node::RpcOutOfBandNode;
use p2poolv2_lib::out_of_band::notes::{Announce, ErrandState};
use p2poolv2_lib::out_of_band::payload::Payload;
use p2poolv2_lib::out_of_band::proof::{DEFAULT_PROOF_MESSAGE, DoubleSpendProof, send_proofs};
use p2poolv2_lib::out_of_band::proposal::{canonical_order, ctor_key, proposal_block};
use p2poolv2_lib::out_of_band::rules::{DEFAULT_MAX_INPUTS, SIGHASH_UTXOS};
use p2poolv2_lib::out_of_band::service::{
    News, OutOfBandCmd, OutOfBandHandle, OutOfBandSettings, Placed, Refused, run_out_of_band,
};
use p2poolv2_lib::out_of_band::template::Room;
use p2poolv2_lib::out_of_band::voucher::{self, Voucher};
use p2poolv2_lib::shares::bch_schnorr;
use p2poolv2_lib::shares::bch_trade::TradeKey;
use p2poolv2_lib::shares::share_block::ShareBlock;
use p2poolv2_lib::stratum::node_p2p_listener::network_magic;
use p2poolv2_lib::stratum::work::block_template::{BlockTemplate, TemplateTransaction};
use p2poolv2_lib::stratum::work::notify::NotifyCmd;
use p2poolv2_lib::stratum::work::tracker::CoinbaseSize;
use p2poolv2_lib::test_utils::{TRADE_BUYER_SECRET_KEY, TRADE_SELLER_SECRET_KEY};
use serde_json::json;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const BCHN_TEMPLATE: &str = include_str!("../../bitcoindrpc/test_data/bchn-regtest-template.json");

/// Bytes in the data output: over the 223 bytes default relay allows, so
/// the node refuses the transaction from its mempool.
const DATA_BYTES: usize = 1_000;

/// The fee each refused transaction pays, well over the bar.
const FEE: u64 = 100_000_000;

/// What each commit burns, well over the node's price for its payload.
const BURNED: u64 = 100_000;

/// The script a test coin's P2SH hash commits to. Anyone can spend it with
/// no signature: `OP_1 OP_1 OP_DROP` leaves one true item, and its push is
/// three bytes, so the unlocking script is minimal.
fn redeem_script() -> ScriptBuf {
    Builder::new()
        .push_opcode(OP_TRUE)
        .push_opcode(OP_TRUE)
        .push_opcode(OP_DROP)
        .into_script()
}

fn anyone_can_spend() -> ScriptBuf {
    ScriptBuf::new_p2sh(&redeem_script().script_hash())
}

fn unlock() -> ScriptBuf {
    let redeem = PushBytesBuf::try_from(redeem_script().into_bytes()).unwrap();
    Builder::new().push_slice(redeem).into_script()
}

fn spend(coin: OutPoint, output: Vec<TxOut>) -> Transaction {
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: coin,
            script_sig: unlock(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output,
    }
}

fn fee_for(value: u64) -> u64 {
    FEE.min(value / 4)
}

/// A spend of `coin`, worth `value`, with a 1,000-byte data output that
/// default relay refuses, paying [`fee_for`]`(value)`.
fn refused_spend(coin: OutPoint, value: u64) -> Transaction {
    let data = PushBytesBuf::try_from(vec![0x6f; DATA_BYTES]).unwrap();
    spend(
        coin,
        vec![
            TxOut {
                value: Amount::ZERO,
                script_pubkey: Builder::new()
                    .push_opcode(OP_RETURN)
                    .push_slice(data)
                    .into_script(),
            },
            TxOut {
                value: Amount::from_sat(value - fee_for(value)),
                script_pubkey: anyone_can_spend(),
            },
        ],
    )
}

/// The commit that names `payload`, burning [`BURNED`] of `coin`, worth
/// `value`. The payload may be mined for ten blocks from the one at
/// `next_height`, the first that can hold the commit.
fn commit_to(payload: &Transaction, coin: OutPoint, value: u64, next_height: u64) -> Transaction {
    let note = Note {
        id: payload.compute_txid(),
        size: u32::try_from(serialize(payload).len()).unwrap(),
        expiry: u32::try_from(next_height).unwrap() + 10,
    };
    spend(
        coin,
        vec![
            TxOut {
                value: Amount::from_sat(BURNED),
                script_pubkey: note.script(),
            },
            TxOut {
                value: Amount::from_sat(value - BURNED - 10_000),
                script_pubkey: anyone_can_spend(),
            },
        ],
    )
}

/// The template the node would serve on its tip, with no transactions, in a
/// block as small as chipnet's since it mines one a minute: 200,000 bytes
/// and 1,418 SigChecks, fewer than one transaction may run.
fn template_on(next: &NextBlock) -> BlockTemplate {
    let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
    template.previousblockhash = next.previous.to_string();
    template.height = u32::try_from(next.height).unwrap();
    template.curtime = next.time;
    template.mintime = next.time;
    template.bits = format!("{:08x}", next.bits.to_consensus());
    template.coinbasevalue = next.coinbase_value;
    template.sizelimit = 200_000;
    template.sigoplimit = 1_418;
    template.transactions.clear();
    template
}

/// Mine a block whose coinbase pays two coins anyone can spend, and mature
/// it. Returns the two coins and their value.
async fn two_coins(node: &bitcoindrpc::BitcoindRpcClient) -> (OutPoint, OutPoint, u64) {
    let next = next_block(node).await;
    let value = next.coinbase_value / 2;
    let output = TxOut {
        value: Amount::from_sat(value),
        script_pubkey: anyone_can_spend(),
    };
    let paying = coinbase(next.height, vec![output.clone(), output]);
    submit_block(node, &next, paying.clone(), Vec::new()).await;
    mine(node, 100).await;
    let txid = paying.compute_txid();
    (OutPoint::new(txid, 0), OutPoint::new(txid, 1), value)
}

/// Start the service on the regtest node, sending its proofs to `proofs`.
/// Returns its handle, its template input and its template output.
fn start_service(
    proofs: Option<mpsc::Sender<DoubleSpendProof>>,
) -> (
    OutOfBandHandle,
    mpsc::Sender<NotifyCmd>,
    mpsc::Receiver<NotifyCmd>,
) {
    let (handle, commands) = OutOfBandHandle::new();
    let (input, output) = run_service(commands, proofs, None);
    (handle, input, output)
}

/// Run the service on the regtest node with `commands`, sending its proofs
/// to `proofs` and telling its news to `news`. Returns its template input
/// and output.
fn run_service(
    commands: mpsc::Receiver<OutOfBandCmd>,
    proofs: Option<mpsc::Sender<DoubleSpendProof>>,
    news: Option<News>,
) -> (mpsc::Sender<NotifyCmd>, mpsc::Receiver<NotifyCmd>) {
    let rpc = BitcoinRpcConfig {
        url: std::env::var("P2POOL_TEST_NODE_RPC_URL").unwrap(),
        username: std::env::var("P2POOL_TEST_NODE_RPC_USER").unwrap_or_default(),
        password: std::env::var("P2POOL_TEST_NODE_RPC_PASSWORD").unwrap_or_default(),
    };
    let settings = OutOfBandSettings {
        bar: BarSettings::default(),
        room: Room::default(),
        max_inputs: DEFAULT_MAX_INPUTS,
        max_held_bytes: DEFAULT_MAX_HELD_BYTES,
        max_waiting_bytes: DEFAULT_MAX_WAITING_BYTES,
        max_unchecked_bytes: DEFAULT_MAX_UNCHECKED_BYTES,
        network: BitcoinCashNetwork::Regtest,
        envelope: EnvelopeSettings::default(),
        coinbase_size: CoinbaseSize::default(),
    };
    let (input, out_of_band_input) = mpsc::channel(16);
    let (out_of_band_output, output) = mpsc::channel(16);
    tokio::spawn(run_out_of_band(
        Arc::new(RpcOutOfBandNode::new(&rpc, &rpc).unwrap()),
        settings,
        out_of_band_input,
        out_of_band_output,
        commands,
        proofs,
        news,
    ));
    (input, output)
}

/// A pool node with the service on the regtest node.
struct Member {
    pool: PoolNode,
    templates: mpsc::Sender<NotifyCmd>,
    jobs: mpsc::Receiver<NotifyCmd>,
}

impl Member {
    /// Start one on `chain` that listens on `port`, dials the nodes on
    /// `dials` and signs its own notes with `key`.
    async fn start(port: u16, dials: &[u16], chain: &[ShareBlock], key: Option<TradeKey>) -> Self {
        let (service, commands) = OutOfBandHandle::new();
        let (network, news) = notes_network(chain, service, key);
        let (templates, jobs) = run_service(commands, None, Some(news));
        Self {
            pool: PoolNode::start(port, dials, chain, network).await,
            templates,
            jobs,
        }
    }

    /// Give the service the node's template for `next`, which its first job
    /// passes on as it is.
    async fn work_on(&mut self, next: &NextBlock) {
        self.templates
            .send(NotifyCmd::SendToAll {
                template: Arc::new(template_on(next)),
            })
            .await
            .unwrap();
        assert!(
            matches!(received(&mut self.jobs).await, NotifyCmd::SendToAll { template } if template.transactions.is_empty())
        );
    }

    /// The next job, which mines `payload` and nothing else.
    async fn job_with(&mut self, payload: &Transaction) -> Arc<BlockTemplate> {
        let NotifyCmd::SendToAll { template } = received(&mut self.jobs).await else {
            panic!("expected a job with the payload");
        };
        assert_eq!(txids(&template), vec![payload.compute_txid().to_string()]);
        template
    }
}

/// Mine the block of `job` on `next`, with `beside` in it, claiming all the
/// job's fees.
async fn mine_job(
    node: &BitcoindRpcClient,
    next: &NextBlock,
    job: &BlockTemplate,
    beside: Option<Transaction>,
) {
    let output = TxOut {
        value: Amount::from_sat(job.coinbasevalue),
        script_pubkey: burn_script(),
    };
    let mut transactions = job.decode_transactions().unwrap();
    transactions.extend(beside);
    submit_block(
        node,
        next,
        coinbase(next.height, vec![output]),
        transactions,
    )
    .await;
}

/// The key the P2PKH test coin is locked to.
fn key() -> TradeKey {
    TradeKey::new(PrivateKey::from_slice(&TRADE_SELLER_SECRET_KEY, NetworkKind::Test).unwrap())
}

/// `transaction` with its only input signed by [`key`], spending `value`.
fn signed(mut transaction: Transaction, value: u64) -> Transaction {
    let key = key();
    let signature = key
        .sign_input(
            &transaction,
            0,
            key.p2pkh_script().as_bytes(),
            Amount::from_sat(value),
        )
        .unwrap();
    transaction.input[0].script_sig = Builder::new()
        .push_slice(PushBytesBuf::try_from(signature).unwrap())
        .push_slice(PushBytesBuf::try_from(key.public_key().to_vec()).unwrap())
        .into_script();
    transaction
}

/// Mine a block whose coinbase pays one P2PKH coin to [`key`], and mature
/// it. Returns the coin and its value.
async fn p2pkh_coin(node: &bitcoindrpc::BitcoindRpcClient) -> (OutPoint, u64) {
    let next = next_block(node).await;
    let paying = coinbase(
        next.height,
        vec![TxOut {
            value: Amount::from_sat(next.coinbase_value),
            script_pubkey: key().p2pkh_script(),
        }],
    );
    submit_block(node, &next, paying.clone(), Vec::new()).await;
    mine(node, 100).await;
    (OutPoint::new(paying.compute_txid(), 0), next.coinbase_value)
}

async fn received(output: &mut mpsc::Receiver<NotifyCmd>) -> NotifyCmd {
    tokio::time::timeout(Duration::from_secs(30), output.recv())
        .await
        .expect("the service sent nothing")
        .expect("the service stopped")
}

fn txids(template: &BlockTemplate) -> Vec<String> {
    template
        .transactions
        .iter()
        .map(|transaction| transaction.txid.clone())
        .collect()
}

/// A refused transaction goes from the service into a template, and a block
/// built on that template is accepted. A second one, held, is dropped with
/// clean jobs once the node's mempool takes a standard spend of its coin.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_mines_a_refused_transaction() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (first_coin, second_coin, value) = two_coins(&node).await;

    // Default relay refuses the transaction.
    let first = refused_spend(first_coin, value);
    assert!(serialize(&first).len() > DATA_BYTES);
    let refused = node
        .request::<serde_json::Value>("sendrawtransaction", vec![json!(serialize_hex(&first))])
        .await;
    assert!(refused.is_err(), "the node took a non-standard transaction");

    let (handle, input, mut output) = start_service(None);

    // The plain template passes through at once.
    let next = next_block(&node).await;
    let plain = Arc::new(template_on(&next));
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await
        .unwrap();
    assert!(
        matches!(received(&mut output).await, NotifyCmd::SendToAll { template } if template.transactions.is_empty())
    );

    // Handed to the service, it is checked, priced and held.
    let accepted = handle
        .submit(vec![serialize(&first)], Route::Local)
        .await
        .unwrap();
    let fee = fee_for(value);
    assert_eq!(accepted.id, first.compute_txid());
    assert_eq!(accepted.fee, fee);
    assert!(
        accepted.bar <= accepted.fee,
        "bar {} over fee {}",
        accepted.bar,
        accepted.fee
    );
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected the filled template");
    };
    assert_eq!(txids(&filled), vec![first.compute_txid().to_string()]);
    assert_eq!(filled.coinbasevalue, plain.coinbasevalue + fee);
    assert!(filled.provided.is_none());

    // A block on the filled template claiming its whole coinbase value is
    // accepted, and the refused transaction is mined.
    let output_value = TxOut {
        value: Amount::from_sat(filled.coinbasevalue),
        script_pubkey: burn_script(),
    };
    let block = submit_block(
        &node,
        &next,
        coinbase(next.height, vec![output_value]),
        filled.decode_transactions().unwrap(),
    )
    .await;
    assert!(
        block
            .txdata
            .iter()
            .any(|transaction| transaction.compute_txid() == first.compute_txid())
    );
    let change = call(
        &node,
        "gettxout",
        vec![
            json!(first.compute_txid().to_string()),
            json!(1),
            json!(false),
        ],
    )
    .await;
    assert_eq!(change["confirmations"], 1);

    // On the next tip the mined transaction is no longer held.
    let next = next_block(&node).await;
    let plain = Arc::new(template_on(&next));
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await
        .unwrap();
    assert!(
        matches!(received(&mut output).await, NotifyCmd::SendToAll { template } if template.transactions.is_empty())
    );
    assert_eq!(handle.status().await.unwrap().held, 0);

    // A second refused transaction is held and put in work.
    let second = refused_spend(second_coin, value);
    handle
        .submit(vec![serialize(&second)], Route::Local)
        .await
        .unwrap();
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected the filled template");
    };
    assert_eq!(txids(&filled), vec![second.compute_txid().to_string()]);

    // The node's mempool takes a standard spend of the same coin. On the
    // next template the service finds the coin spent and drops the held
    // transaction from live jobs.
    let public = spend(
        second_coin,
        vec![TxOut {
            value: Amount::from_sat(value - 10_000),
            script_pubkey: anyone_can_spend(),
        }],
    );
    let taken = call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&public))],
    )
    .await;
    assert_eq!(
        Txid::from_str(taken.as_str().unwrap()).unwrap(),
        public.compute_txid()
    );
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await
        .unwrap();
    let NotifyCmd::Drop { template, dropped } = received(&mut output).await else {
        panic!("expected the held transaction dropped");
    };
    assert_eq!(dropped, vec![second.compute_txid()]);
    assert!(template.transactions.is_empty());
    let status = handle.status().await.unwrap();
    assert_eq!((status.held, status.in_work), (0, 0));
    // It is remembered in case a reorg takes the public spend out, but it
    // does not wait for room.
    assert_eq!(status.waiting, 0);

    // The same payload is now a lost race.
    let refused = handle
        .submit(vec![serialize(&second)], Route::Local)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            p2poolv2_lib::out_of_band::service::Refused::LostRace(_)
        ),
        "{refused:?}"
    );
}

/// An envelope: a standard commit naming a refused transaction, burning its
/// price, is mined. Its bytes, refused while no block holds the commit, are
/// taken once the commit is in the tip, at the envelope's bar, and the
/// block built on the filled template mines them.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_takes_envelope_bytes_after_their_commit() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (commit_coin, payload_coin, value) = two_coins(&node).await;
    let payload = refused_spend(payload_coin, value);
    let (handle, input, mut output) = start_service(None);

    // No block holds a commit yet: the bytes are refused unchecked.
    let next = next_block(&node).await;
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next)),
        })
        .await
        .unwrap();
    received(&mut output).await;
    let refused = handle
        .submit(vec![serialize(&payload)], Route::Envelope)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            p2poolv2_lib::out_of_band::service::Refused::Envelope(_)
        ),
        "{refused:?}"
    );

    // The commit is standard: the node relays it, and the next block mines
    // it with its burned output.
    let commit = commit_to(&payload, commit_coin, value, next.height);
    let taken = call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&commit))],
    )
    .await;
    assert_eq!(
        Txid::from_str(taken.as_str().unwrap()).unwrap(),
        commit.compute_txid()
    );
    mine(&node, 1).await;
    let change = call(
        &node,
        "gettxout",
        vec![
            json!(commit.compute_txid().to_string()),
            json!(1),
            json!(false),
        ],
    )
    .await;
    assert_eq!(change["confirmations"], 1);

    // On the template after the commit's block the bytes are taken, at
    // the envelope's bar, and go into the template.
    let next = next_block(&node).await;
    let plain = Arc::new(template_on(&next));
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await
        .unwrap();
    received(&mut output).await;
    let accepted = handle
        .submit(vec![serialize(&payload)], Route::Envelope)
        .await
        .unwrap();
    assert_eq!(accepted.id, payload.compute_txid());
    assert!(accepted.bar <= accepted.fee);
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected the filled template");
    };
    assert_eq!(txids(&filled), vec![payload.compute_txid().to_string()]);

    let output_value = TxOut {
        value: Amount::from_sat(filled.coinbasevalue),
        script_pubkey: burn_script(),
    };
    let block = submit_block(
        &node,
        &next,
        coinbase(next.height, vec![output_value]),
        filled.decode_transactions().unwrap(),
    )
    .await;
    assert!(
        block
            .txdata
            .iter()
            .any(|transaction| transaction.compute_txid() == payload.compute_txid())
    );
}

/// Two pool nodes, each with its own service. A refused transaction that
/// one operator sends with a note reaches the other node, whose service
/// checks it for itself, and is mined in a block of the other node's work.
/// That block holds an envelope's commit, and the bytes it names travel the
/// same way into the next block.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_another_pool_node_mines_what_one_announces() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (coins, value) = many_coins(&node, vec![anyone_can_spend(); 3]).await;
    let noted = refused_spend(coins[0], value);
    let enveloped = refused_spend(coins[1], value);

    let chain = share_chain(&[key()]);
    let mut first = Member::start(7907, &[], &chain, Some(key())).await;
    let mut second = Member::start(7908, &[7907], &chain, None).await;
    let next = next_block(&node).await;
    first.work_on(&next).await;
    second.work_on(&next).await;
    first.pool.wait_until_it_can_announce().await;

    let submitted = first
        .pool
        .notes
        .submit(vec![serialize(&noted)], Announce::Fast)
        .await
        .unwrap();
    assert_eq!(submitted.accepted.fee, fee_for(value));
    assert_eq!(submitted.not_announced, None);
    first.job_with(&noted).await;
    let job = second.job_with(&noted).await;
    let commit = commit_to(&enveloped, coins[2], value, next.height);
    mine_job(&node, &next, &job, Some(commit)).await;

    // The note's payload is mined, so neither node offers it any more.
    let next = next_block(&node).await;
    first.work_on(&next).await;
    second.work_on(&next).await;
    for member in [&first, &second] {
        member
            .pool
            .wait_for("nothing offered", |status| status.live == 0)
            .await;
    }

    let submitted = first
        .pool
        .notes
        .submit(vec![serialize(&enveloped)], Announce::Envelope)
        .await
        .unwrap();
    assert_eq!(submitted.accepted.fee, fee_for(value));
    assert_eq!(submitted.not_announced, None);
    first.job_with(&enveloped).await;
    let job = second.job_with(&enveloped).await;
    mine_job(&node, &next, &job, None).await;

    first.pool.stop().await;
    second.pool.stop().await;
}

/// A refused transaction one operator sends out privately is held by no
/// service until the other node, asked to announce it, has checked it. That
/// node mines it, and its sender gets it back with that node's note.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_another_node_mines_a_private_transaction() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (coins, value) = many_coins(&node, vec![anyone_can_spend()]).await;
    let private = refused_spend(coins[0], value);

    let relayer_key = || {
        TradeKey::new(PrivateKey::from_slice(&TRADE_BUYER_SECRET_KEY, NetworkKind::Test).unwrap())
    };
    let chain = share_chain(&[key(), relayer_key()]);
    let mut sender = Member::start(7912, &[], &chain, Some(key())).await;
    let mut relayer = Member::start(7913, &[7912], &chain, Some(relayer_key())).await;
    let next = next_block(&node).await;
    sender.work_on(&next).await;
    relayer.work_on(&next).await;
    for member in [&sender, &relayer] {
        member
            .pool
            .wait_for("a node that announces for others", |status| {
                status.relayers.len() == 1
                    && status.relayer_key.as_ref().is_some_and(|key| key.worth > 0)
            })
            .await;
    }

    let raw = vec![serialize(&private)];
    let submitted = sender.pool.notes.submit(raw, Announce::Private).await;
    let submitted = submitted.unwrap();
    assert_eq!(submitted.accepted.fee, fee_for(value));
    assert_eq!(submitted.accepted.placed, Placed::WithRelayer);
    let job = relayer.job_with(&private).await;
    sender.job_with(&private).await;
    let relayer_hash = relayer_key().pubkey_hash().to_lower_hex_string();
    sender
        .pool
        .wait_for("its transaction announced", |status| {
            matches!(&status.sent_through_relayers[..], [errand]
                if errand.told == [relayer_hash.as_str()]
                    && matches!(errand.state, ErrandState::Announced { .. }))
        })
        .await;

    mine_job(&node, &next, &job, None).await;
    let next = next_block(&node).await;
    sender.work_on(&next).await;
    sender
        .pool
        .wait_for("nothing left to send", |status| {
            status.live == 0 && status.sent_through_relayers.is_empty()
        })
        .await;
    sender.pool.stop().await;
    relayer.pool.stop().await;
}

/// A miner on someone else's pool node hands that node a refused transaction
/// with a line signed in the wallet that owns his shares. The node announces
/// it with its own key, another pool node's block mines it, and the first one
/// says so to whoever asks after that.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_a_wallets_signature_gets_a_transaction_mined() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (coins, value) = many_coins(&node, vec![anyone_can_spend()]).await;
    let sent = refused_spend(coins[0], value);
    let id = sent.compute_txid();

    let wallet = PrivateKey::from_slice(&TRADE_BUYER_SECRET_KEY, NetworkKind::Test).unwrap();
    let chain = share_chain(&[key(), TradeKey::new(wallet)]);
    let mut host = Member::start(7914, &[], &chain, Some(key())).await;
    let mut miner = Member::start(7915, &[7914], &chain, None).await;
    let next = next_block(&node).await;
    host.work_on(&next).await;
    miner.work_on(&next).await;
    host.pool
        .wait_for("a peer, work of its own and a template", |status| {
            status.peers == 1
                && status.next_height > 0
                && status.relayer_key.as_ref().is_some_and(|key| key.worth > 0)
        })
        .await;

    let mined_at = u32::try_from(next.height).unwrap();
    let until = mined_at + 900;
    let line = voucher::text(
        BitcoinCashNetwork::Regtest,
        chain[0].block_hash(),
        &id,
        until,
    );
    let digest = Message::from_digest(signed_msg_hash(&line).to_byte_array());
    let signature = Secp256k1::new().sign_ecdsa_recoverable(&digest, &wallet.inner);
    let signature = BASE64_STANDARD.encode(MessageSignature::new(signature, true).serialize());
    let voucher = Voucher::from_base64(&signature, until).unwrap();
    let submitted = host
        .pool
        .notes
        .submit(vec![serialize(&sent)], Announce::Visitor(Some(voucher)))
        .await
        .unwrap();
    assert_eq!(submitted.accepted.fee, fee_for(value));
    assert_eq!(submitted.not_announced, None);
    host.job_with(&sent).await;
    let job = miner.job_with(&sent).await;
    mine_job(&node, &next, &job, None).await;

    let next = next_block(&node).await;
    host.work_on(&next).await;
    host.pool
        .wait_for("nothing offered", |status| status.live == 0)
        .await;
    let outcome = host.pool.notes.look(id).await;
    assert!(
        matches!(&outcome, Some(Err(Refused::AlreadyPublic { mined_at: Some(height), .. })) if *height == mined_at),
        "{outcome:?}"
    );
    host.pool.stop().await;
    miner.pool.stop().await;
}

/// Two rival envelope commits for the same coin mined in one block are
/// settled by the same-block draw: when the draw winner arrives second, it
/// drops the held loser with clean jobs and takes its place. A third rival
/// committed in the next block is refused while the earlier payload holds.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_settles_same_block_rivals_by_draw() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (commit_a, commit_b, commit_value) = two_coins(&node).await;
    let (commit_c, payload_coin, value) = two_coins(&node).await;
    let fee = fee_for(value);
    let spend_a = refused_spend_with_fee(payload_coin, value, fee);
    let spend_b = refused_spend_with_fee(payload_coin, value, fee + 5_000);
    let spend_c = refused_spend_with_fee(payload_coin, value, fee + 10_000);
    assert_ne!(spend_a.compute_txid(), spend_b.compute_txid());

    let next_height = next_block(&node).await.height;
    let tx_commit_a = commit_to(&spend_a, commit_a, commit_value, next_height);
    let tx_commit_b = commit_to(&spend_b, commit_b, commit_value, next_height);
    call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&tx_commit_a))],
    )
    .await;
    call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&tx_commit_b))],
    )
    .await;
    mine(&node, 1).await;

    let best = call(&node, "getbestblockhash", Vec::new()).await;
    let block_hash = BlockHash::from_str(best.as_str().unwrap()).unwrap();
    let (winner, loser) = if draw_key(block_hash, spend_a.compute_txid())
        < draw_key(block_hash, spend_b.compute_txid())
    {
        (spend_a, spend_b)
    } else {
        (spend_b, spend_a)
    };

    let (handle, input, mut output) = start_service(None);
    let next = next_block(&node).await;
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next)),
        })
        .await
        .unwrap();
    received(&mut output).await;

    handle
        .submit(vec![serialize(&loser)], Route::Envelope)
        .await
        .unwrap();
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected the loser in a filled template");
    };
    assert_eq!(txids(&filled), vec![loser.compute_txid().to_string()]);

    let accepted = handle
        .submit(vec![serialize(&winner)], Route::Envelope)
        .await
        .unwrap();
    assert_eq!(accepted.id, winner.compute_txid());
    let NotifyCmd::Drop { dropped, .. } = received(&mut output).await else {
        panic!("expected clean jobs dropping the draw loser");
    };
    assert_eq!(dropped, vec![loser.compute_txid()]);
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected the winner in a filled template");
    };
    assert_eq!(txids(&filled), vec![winner.compute_txid().to_string()]);

    // A third rival committed in a later block is refused while the earlier
    // block payload holds.
    let tx_commit_c = commit_to(&spend_c, commit_c, value, next_height);
    call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&tx_commit_c))],
    )
    .await;
    mine(&node, 1).await;
    let next = next_block(&node).await;
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next)),
        })
        .await
        .unwrap();
    received(&mut output).await;
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected the winner to remain in the template");
    };
    assert_eq!(txids(&filled), vec![winner.compute_txid().to_string()]);

    let refused = handle
        .submit(vec![serialize(&spend_c)], Route::Envelope)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            p2poolv2_lib::out_of_band::service::Refused::Held(ref reason) if reason.contains("earlier block")
        ),
        "{refused:?}"
    );
    let output_value = TxOut {
        value: Amount::from_sat(filled.coinbasevalue),
        script_pubkey: burn_script(),
    };
    let block = submit_block(
        &node,
        &next,
        coinbase(next.height, vec![output_value]),
        filled.decode_transactions().unwrap(),
    )
    .await;
    assert!(
        block
            .txdata
            .iter()
            .any(|transaction| transaction.compute_txid() == winner.compute_txid())
    );
}

/// A held transaction's P2PKH coin is spent by a payment the node's mempool
/// takes. The service builds a double-spend proof from the two spends and
/// sends it to the node as a peer; BCHN checks both signatures against the
/// coin and keeps the proof for the payment.
#[tokio::test]
#[ignore = "needs a BCHN regtest node: set P2POOL_TEST_NODE_RPC_URL and P2POOL_TEST_NODE_P2P_ADDRESS"]
async fn dsproof_regtest_a_public_spend_of_a_held_coin_reaches_the_node() {
    let node = regtest_node();
    let address = std::env::var("P2POOL_TEST_NODE_P2P_ADDRESS")
        .expect("set P2POOL_TEST_NODE_P2P_ADDRESS to the regtest node's P2P address");
    mine(&node, 1).await;
    let (coin, value) = p2pkh_coin(&node).await;

    let (proofs_tx, proofs_rx) = mpsc::channel(8);
    tokio::spawn(send_proofs(
        proofs_rx,
        address,
        network_magic(Some(BitcoinCashNetwork::Regtest), Network::Regtest),
        DEFAULT_PROOF_MESSAGE.to_string(),
    ));
    let (handle, input, mut output) = start_service(Some(proofs_tx));
    let next = next_block(&node).await;
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next)),
        })
        .await
        .unwrap();
    received(&mut output).await;

    // The node refuses the payload; the service holds it.
    let payload = signed(refused_spend(coin, value), value);
    let refused = node
        .request::<serde_json::Value>("sendrawtransaction", vec![json!(serialize_hex(&payload))])
        .await;
    assert!(refused.is_err(), "the node took a non-standard transaction");
    handle
        .submit(vec![serialize(&payload)], Route::Local)
        .await
        .unwrap();
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected the filled template");
    };
    assert_eq!(txids(&filled), vec![payload.compute_txid().to_string()]);

    // The node's mempool takes a standard payment from the same coin.
    let public = signed(
        spend(
            coin,
            vec![TxOut {
                value: Amount::from_sat(value - 10_000),
                script_pubkey: key().p2pkh_script(),
            }],
        ),
        value,
    );
    call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&public))],
    )
    .await;
    handle.public_spend(public.clone());

    // BCHN keeps the proof the service built, byte for byte.
    let expected = DoubleSpendProof::build(coin, &key().p2pkh_script(), &payload, &public)
        .unwrap()
        .to_bytes()
        .to_lower_hex_string();
    let public_txid = public.compute_txid().to_string();
    let mut kept = None;
    for _ in 0..60 {
        if let Ok(found) = node
            .request::<serde_json::Value>("getdsproof", vec![json!(public_txid), json!(1)])
            .await
            && !found.is_null()
        {
            kept = Some(found);
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let kept = kept.expect("the node kept no double-spend proof for the payment");
    assert_eq!(kept["hex"], expected);
    assert_eq!(kept["txid"], public_txid);
    let NotifyCmd::Drop { dropped, .. } = received(&mut output).await else {
        panic!("expected the held transaction dropped");
    };
    assert_eq!(dropped, vec![payload.compute_txid()]);
}

/// An envelope commit mined on chain names a refused P2PKH spend that
/// conflicts with a standard payment already in the node mempool (and fed
/// live while the template stays empty). When the envelope bytes arrive,
/// the service refuses them as a lost race, verifies both signatures, sends
/// the double-spend proof to the node, and BCHN keeps it byte for byte.
#[tokio::test]
#[ignore = "needs a BCHN regtest node: set P2POOL_TEST_NODE_RPC_URL and P2POOL_TEST_NODE_P2P_ADDRESS"]
async fn dsproof_regtest_an_envelope_conflicting_with_the_mempool_sends_a_proof() {
    let node = regtest_node();
    let address = std::env::var("P2POOL_TEST_NODE_P2P_ADDRESS")
        .expect("set P2POOL_TEST_NODE_P2P_ADDRESS to the regtest node's P2P address");
    mine(&node, 1).await;
    let (commit_coin, _, commit_value) = two_coins(&node).await;
    let (coin, value) = p2pkh_coin(&node).await;

    let payload = signed(refused_spend(coin, value), value);
    let next = next_block(&node).await;
    let commit = commit_to(&payload, commit_coin, commit_value, next.height);
    call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&commit))],
    )
    .await;
    mine(&node, 1).await;

    let (proofs_tx, proofs_rx) = mpsc::channel(8);
    tokio::spawn(send_proofs(
        proofs_rx,
        address,
        network_magic(Some(BitcoinCashNetwork::Regtest), Network::Regtest),
        DEFAULT_PROOF_MESSAGE.to_string(),
    ));
    let (handle, input, mut output) = start_service(Some(proofs_tx));
    let next = next_block(&node).await;
    // Empty template: the public payment is known only via PublicSpend.
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next)),
        })
        .await
        .unwrap();
    received(&mut output).await;

    let public = signed(
        spend(
            coin,
            vec![TxOut {
                value: Amount::from_sat(value - 10_000),
                script_pubkey: key().p2pkh_script(),
            }],
        ),
        value,
    );
    call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&public))],
    )
    .await;
    handle.public_spend(public.clone());

    let refused = handle
        .submit(vec![serialize(&payload)], Route::Envelope)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            p2poolv2_lib::out_of_band::service::Refused::LostRace(_)
        ),
        "{refused:?}"
    );

    let expected = DoubleSpendProof::build(coin, &key().p2pkh_script(), &payload, &public)
        .unwrap()
        .to_bytes()
        .to_lower_hex_string();
    let public_txid = public.compute_txid().to_string();
    let mut kept = None;
    for _ in 0..60 {
        if let Ok(found) = node
            .request::<serde_json::Value>("getdsproof", vec![json!(public_txid), json!(1)])
            .await
            && !found.is_null()
        {
            kept = Some(found);
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let kept = kept.expect("the node kept no double-spend proof for the payment");
    assert_eq!(kept["hex"], expected);
    assert_eq!(kept["txid"], public_txid);
}

/// Number of P2SH outputs used to push a consensus-valid transaction past the
/// 100 kB standard relay limit (`tx-size`).
const OVERSIZED_OUTPUTS: usize = 3_200;

/// Value of each output in [`oversized_spend`], safely above the P2SH dust
/// floor (540 sat).
const OVERSIZED_OUTPUT_VALUE: u64 = 1_000;

/// Standard `SIGHASH_ALL | SIGHASH_FORKID | SIGHASH_UTXOS` sighash byte.
const SIGHASH_ALL_FORKID_UTXOS: u8 = 0x41 | SIGHASH_UTXOS;

fn bad_unlock() -> ScriptBuf {
    Builder::new().push_opcode(OP_FALSE).into_script()
}

fn data_output() -> TxOut {
    let data = PushBytesBuf::try_from(vec![0x6f; DATA_BYTES]).unwrap();
    TxOut {
        value: Amount::ZERO,
        script_pubkey: Builder::new()
            .push_opcode(OP_RETURN)
            .push_slice(data)
            .into_script(),
    }
}

fn refused_spend_with_fee(coin: OutPoint, value: u64, fee: u64) -> Transaction {
    spend(
        coin,
        vec![
            data_output(),
            TxOut {
                value: Amount::from_sat(value - fee),
                script_pubkey: anyone_can_spend(),
            },
        ],
    )
}

fn dust_spend(coin: OutPoint, value: u64, fee: u64) -> Transaction {
    spend(
        coin,
        vec![
            TxOut {
                value: Amount::from_sat(1),
                script_pubkey: anyone_can_spend(),
            },
            TxOut {
                value: Amount::from_sat(value - fee - 1),
                script_pubkey: anyone_can_spend(),
            },
        ],
    )
}

fn oversized_spend(coin: OutPoint, value: u64, fee: u64) -> Transaction {
    let total_small = OVERSIZED_OUTPUTS as u64 * OVERSIZED_OUTPUT_VALUE;
    let mut outputs = Vec::with_capacity(OVERSIZED_OUTPUTS + 1);
    let script = anyone_can_spend();
    for _ in 0..OVERSIZED_OUTPUTS {
        outputs.push(TxOut {
            value: Amount::from_sat(OVERSIZED_OUTPUT_VALUE),
            script_pubkey: script.clone(),
        });
    }
    outputs.push(TxOut {
        value: Amount::from_sat(value - total_small - fee),
        script_pubkey: script,
    });
    spend(coin, outputs)
}

fn encode_into<T: Encodable>(value: &T, bytes: &mut Vec<u8>) {
    value
        .consensus_encode(bytes)
        .expect("encoding into a Vec does not fail");
}

/// Sign input 0 of a single-input P2PKH transaction with
/// `SIGHASH_ALL | SIGHASH_FORKID | SIGHASH_UTXOS` (`0x61`), using BCH Schnorr.
fn sign_p2pkh_sighash_utxos(mut transaction: Transaction, value: u64) -> Transaction {
    let signing_key = key();
    let script_code = signing_key.p2pkh_script();
    let spent_utxo = TxOut {
        value: Amount::from_sat(value),
        script_pubkey: script_code.clone(),
    };
    let mut prevouts_bytes = Vec::with_capacity(36);
    encode_into(&transaction.input[0].previous_output, &mut prevouts_bytes);
    let hash_prevouts = sha256d::Hash::hash(&prevouts_bytes);

    let mut utxos_bytes = Vec::with_capacity(40);
    encode_into(&spent_utxo, &mut utxos_bytes);
    let hash_utxos = sha256d::Hash::hash(&utxos_bytes);

    let mut seq_bytes = Vec::with_capacity(4);
    seq_bytes.extend_from_slice(
        &transaction.input[0]
            .sequence
            .to_consensus_u32()
            .to_le_bytes(),
    );
    let hash_sequences = sha256d::Hash::hash(&seq_bytes);

    let mut outputs_bytes = Vec::with_capacity(transaction.output.len() * 34);
    for output in &transaction.output {
        encode_into(output, &mut outputs_bytes);
    }
    let hash_outputs = sha256d::Hash::hash(&outputs_bytes);

    let mut preimage = Vec::with_capacity(200);
    preimage.extend_from_slice(&transaction.version.0.to_le_bytes());
    preimage.extend_from_slice(hash_prevouts.as_byte_array());
    preimage.extend_from_slice(hash_utxos.as_byte_array());
    preimage.extend_from_slice(hash_sequences.as_byte_array());
    encode_into(&transaction.input[0].previous_output, &mut preimage);
    encode_into(
        &bitcoin::consensus::encode::VarInt::from(script_code.len()),
        &mut preimage,
    );
    preimage.extend_from_slice(script_code.as_bytes());
    preimage.extend_from_slice(&value.to_le_bytes());
    preimage.extend_from_slice(
        &transaction.input[0]
            .sequence
            .to_consensus_u32()
            .to_le_bytes(),
    );
    preimage.extend_from_slice(hash_outputs.as_byte_array());
    preimage.extend_from_slice(&transaction.lock_time.to_consensus_u32().to_le_bytes());
    preimage.extend_from_slice(&u32::from(SIGHASH_ALL_FORKID_UTXOS).to_le_bytes());
    let digest = sha256d::Hash::hash(&preimage).to_byte_array();

    let sig = bch_schnorr::sign(&TRADE_SELLER_SECRET_KEY, &digest).unwrap();
    let mut sig_with_type = Vec::with_capacity(65);
    sig_with_type.extend_from_slice(&sig);
    sig_with_type.push(SIGHASH_ALL_FORKID_UTXOS);
    transaction.input[0].script_sig = Builder::new()
        .push_slice(PushBytesBuf::try_from(sig_with_type).unwrap())
        .push_slice(PushBytesBuf::try_from(signing_key.public_key().to_vec()).unwrap())
        .into_script();
    transaction
}

/// Mine one coinbase splitting its subsidy across `scripts`, then mature it.
/// Returns the created outpoints and their equal value.
async fn many_coins(node: &BitcoindRpcClient, scripts: Vec<ScriptBuf>) -> (Vec<OutPoint>, u64) {
    let paid = paid_in_one_block(node, scripts).await;
    mine(node, 100).await;
    paid
}

/// Mine a block whose coinbase pays each of `scripts` the same. Returns the
/// coins, which are not mature yet, and what each is worth.
async fn paid_in_one_block(
    node: &BitcoindRpcClient,
    scripts: Vec<ScriptBuf>,
) -> (Vec<OutPoint>, u64) {
    let next = next_block(node).await;
    let value = next.coinbase_value / scripts.len() as u64;
    let mut outputs = Vec::with_capacity(scripts.len());
    for script_pubkey in scripts {
        outputs.push(TxOut {
            value: Amount::from_sat(value),
            script_pubkey,
        });
    }
    let paying = coinbase(next.height, outputs);
    submit_block(node, &next, paying.clone(), Vec::new()).await;
    let txid = paying.compute_txid();
    let coins = (0..paying.output.len())
        .map(|index| OutPoint::new(txid, index as u32))
        .collect();
    (coins, value)
}

fn build_side_block(
    parent: BlockHash,
    height: u64,
    time: u32,
    bits: CompactTarget,
    tag: &str,
) -> Block {
    let coinbase_tx = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: Builder::new()
                .push_int(height as i64)
                .push_slice(
                    <&bitcoin::script::PushBytes>::try_from(format!("oob reorg {tag}").as_bytes())
                        .unwrap(),
                )
                .into_script(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat((50 * 100_000_000u64) >> (height / 150)),
            script_pubkey: burn_script(),
        }],
    };
    let mut block = Block {
        header: Header {
            version: BlockVersion::from_consensus(0x2000_0000),
            prev_blockhash: parent,
            merkle_root: TxMerkleNode::all_zeros(),
            time,
            bits,
            nonce: 0,
        },
        txdata: vec![coinbase_tx],
    };
    block.header.merkle_root = block.compute_merkle_root().unwrap();
    while block.header.validate_pow(block.header.target()).is_err() {
        block.header.nonce += 1;
    }
    block
}

async fn submit_side(node: &BitcoindRpcClient, block: &Block) {
    let verdict = call(node, "submitblock", vec![json!(serialize_hex(block))]).await;
    assert!(
        verdict.is_null() || verdict == "inconclusive",
        "the node refused the side block: {verdict}"
    );
}

/// Lab experiment 22: a package of two refused transactions (zero-fee parent
/// and a child that pays for both) is checked by one proposal and mined
/// together in canonical order. Child-first, child-alone, overspending child,
/// bad-script child, and a child whose parent is already held are all refused
/// cleanly without leaving half a package held or double-counting fees.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_mines_a_package_and_refuses_a_bad_child() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (coins, value) = many_coins(&node, vec![anyone_can_spend(), anyone_can_spend()]).await;
    let first_coin = coins[0];
    let second_coin = coins[1];
    let fee = value / 4;

    let parent = refused_spend_with_fee(first_coin, value, 0);
    let child = refused_spend_with_fee(OutPoint::new(parent.compute_txid(), 1), value, fee);
    let refused = node
        .request::<serde_json::Value>("sendrawtransaction", vec![json!(serialize_hex(&parent))])
        .await;
    assert!(refused.is_err(), "the node took a non-standard parent");

    let (handle, input, mut output) = start_service(None);
    let next = next_block(&node).await;
    let plain = Arc::new(template_on(&next));
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await
        .unwrap();
    received(&mut output).await;

    // Child first is rejected as not a payload.
    let err = handle
        .submit(vec![serialize(&child), serialize(&parent)], Route::Local)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            p2poolv2_lib::out_of_band::service::Refused::NotAPayload(_)
        ),
        "{err:?}"
    );

    // Child alone cannot find its unmined parent coin.
    let err = handle
        .submit(vec![serialize(&child)], Route::Local)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            p2poolv2_lib::out_of_band::service::Refused::LostRace(_)
        ),
        "{err:?}"
    );

    // Overspending child fails all or nothing.
    let overspending_child = spend(
        OutPoint::new(parent.compute_txid(), 1),
        vec![
            data_output(),
            TxOut {
                value: Amount::from_sat(value + 1),
                script_pubkey: anyone_can_spend(),
            },
        ],
    );
    let err = handle
        .submit(
            vec![serialize(&parent), serialize(&overspending_child)],
            Route::Local,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, p2poolv2_lib::out_of_band::service::Refused::Invalid(_)),
        "{err:?}"
    );
    assert_eq!(handle.status().await.unwrap().held, 0);

    // Bad-script child fails the single block proposal; parent is not held.
    let mut bad_child = refused_spend_with_fee(OutPoint::new(parent.compute_txid(), 1), value, fee);
    bad_child.input[0].script_sig = bad_unlock();
    let err = handle
        .submit(
            vec![serialize(&parent), serialize(&bad_child)],
            Route::Local,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, p2poolv2_lib::out_of_band::service::Refused::Invalid(_)),
        "{err:?}"
    );
    assert_eq!(handle.status().await.unwrap().held, 0);

    // Zero-fee parent plus paying child pass together and are mined in CTOR order.
    let expected_id = Payload::from_transactions(vec![parent.clone(), child.clone()])
        .unwrap()
        .id();
    let accepted = handle
        .submit(vec![serialize(&parent), serialize(&child)], Route::Local)
        .await
        .unwrap();
    assert_eq!(accepted.id, expected_id);
    assert_eq!(
        accepted.txids,
        vec![parent.compute_txid(), child.compute_txid()]
    );
    assert_eq!(accepted.fee, fee);

    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected filled template with package");
    };
    let mut expected_order = vec![parent.clone(), child.clone()];
    canonical_order(&mut expected_order);
    let expected_txids: Vec<String> = expected_order
        .iter()
        .map(|tx| tx.compute_txid().to_string())
        .collect();
    assert_eq!(txids(&filled), expected_txids);
    assert_eq!(filled.coinbasevalue, plain.coinbasevalue + fee);

    let output_value = TxOut {
        value: Amount::from_sat(filled.coinbasevalue),
        script_pubkey: burn_script(),
    };
    let block = submit_block(
        &node,
        &next,
        coinbase(next.height, vec![output_value]),
        filled.decode_transactions().unwrap(),
    )
    .await;
    assert!(
        block
            .txdata
            .iter()
            .any(|tx| tx.compute_txid() == parent.compute_txid())
    );
    assert!(
        block
            .txdata
            .iter()
            .any(|tx| tx.compute_txid() == child.compute_txid())
    );
    let confirmed = call(
        &node,
        "gettxout",
        vec![
            json!(child.compute_txid().to_string()),
            json!(1),
            json!(false),
        ],
    )
    .await;
    assert_eq!(confirmed["confirmations"], 1);

    // Advance tip so the mined package clears.
    let next = next_block(&node).await;
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next)),
        })
        .await
        .unwrap();
    received(&mut output).await;
    assert_eq!(handle.status().await.unwrap().held, 0);

    // A package whose parent is already held is refused without double-counting fees.
    let parent_two = refused_spend_with_fee(second_coin, value, fee);
    let child_two = refused_spend_with_fee(
        OutPoint::new(parent_two.compute_txid(), 1),
        value - fee,
        fee,
    );
    handle
        .submit(vec![serialize(&parent_two)], Route::Local)
        .await
        .unwrap();
    received(&mut output).await;
    let err = handle
        .submit(
            vec![serialize(&parent_two), serialize(&child_two)],
            Route::Local,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, p2poolv2_lib::out_of_band::service::Refused::Held(_)),
        "{err:?}"
    );
    let status = handle.status().await.unwrap();
    assert_eq!((status.held, status.held_fees), (1, fee));
}

/// An output of `value` that anyone can spend.
fn pays(value: u64) -> TxOut {
    TxOut {
        value: Amount::from_sat(value),
        script_pubkey: anyone_can_spend(),
    }
}

/// The notifier takes the cheapest out of a job that the pool's coinbase does
/// not fit, and does not ask the node again. A job that loses one child of a
/// package and the fee listed for that child still makes a valid block.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_a_job_that_lost_a_child_of_a_package_is_valid() {
    let node = regtest_node();
    mine(&node, 1).await;
    let (coin, _, value) = two_coins(&node).await;
    let part = value / 8;
    let parent = spend(
        coin,
        vec![data_output(), pays(3 * part), pays(value - 5 * part)],
    );
    let child = |vout: u32, left: u64| {
        let from_parent = OutPoint::new(parent.compute_txid(), vout);
        spend(from_parent, vec![data_output(), pays(left)])
    };
    let children = [child(1, 2 * part), child(2, part)];
    let (handle, input, mut output) = start_service(None);
    let next = next_block(&node).await;
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next)),
        })
        .await
        .unwrap();
    received(&mut output).await;
    let raw = [&parent, &children[0], &children[1]].map(serialize);
    handle.submit(raw.to_vec(), Route::Local).await.unwrap();
    let NotifyCmd::SendToAll { template } = received(&mut output).await else {
        panic!("expected a job with the package");
    };

    let mut job = BlockTemplate::clone(&template);
    let cheapest = children[0].compute_txid().to_string();
    let index = txids(&job).iter().position(|txid| *txid == cheapest);
    let dropped = job.transactions.remove(index.unwrap());
    assert_eq!(dropped.fee, part);
    job.coinbasevalue -= dropped.fee;
    assert_eq!(job.transactions.len(), 2);
    mine_job(&node, &next, &job, None).await;
}

/// Relay and consensus boundaries proven on BCHN: 1-satoshi dust and >100 kB
/// transactions are refused by relay and mined through the service; a bad
/// unlocking script fails proposal validation; claiming +1 satoshi over the
/// subsidy plus fee fails `validate_block_proposal` with `bad-cb-amount`; a
/// consensus-valid P2PKH `SIGHASH_UTXOS` spend is refused by rules before
/// proposal; an envelope commit burn output never enters the UTXO set and
/// bytes arriving after the next block are refused.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_checks_policy_and_consensus_boundaries() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (coins, value) = many_coins(
        &node,
        vec![
            anyone_can_spend(),
            anyone_can_spend(),
            anyone_can_spend(),
            anyone_can_spend(),
            key().p2pkh_script(),
        ],
    )
    .await;
    let dust_coin = coins[0];
    let oversized_coin = coins[1];
    let bad_coin = coins[2];
    let commit_coin = coins[3];
    let utxos_coin = coins[4];
    let fee = value / 4;

    let (handle, input, mut output) = start_service(None);
    let next = next_block(&node).await;
    let plain = Arc::new(template_on(&next));
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await
        .unwrap();
    received(&mut output).await;

    // 1-satoshi dust output: refused by relay, accepted and mined.
    let dust = dust_spend(dust_coin, value, fee);
    assert!(
        node.request::<serde_json::Value>("sendrawtransaction", vec![json!(serialize_hex(&dust))])
            .await
            .is_err(),
        "the node took a dust transaction"
    );
    // Bad unlocking script: refused at proposal validation.
    let mut bad = refused_spend_with_fee(bad_coin, value, fee);
    bad.input[0].script_sig = bad_unlock();
    let err = handle
        .submit(vec![serialize(&bad)], Route::Local)
        .await
        .unwrap_err();
    assert!(
        matches!(err, p2poolv2_lib::out_of_band::service::Refused::Invalid(_)),
        "{err:?}"
    );

    // +/-1 satoshi proposal boundary directly against the node.
    let exact_proposal =
        proposal_block(&plain, vec![dust.clone()], plain.coinbasevalue + fee).unwrap();
    assert!(node.validate_block_proposal(&exact_proposal).await.is_ok());
    let over_proposal =
        proposal_block(&plain, vec![dust.clone()], plain.coinbasevalue + fee + 1).unwrap();
    match node.validate_block_proposal(&over_proposal).await {
        Err(BitcoindRpcError::ProposalRejected { reason }) => {
            assert!(
                reason.contains("bad-cb-amount"),
                "unexpected reason: {reason}"
            );
        }
        other => panic!("expected bad-cb-amount, got {other:?}"),
    }

    // Consensus-valid P2PKH SIGHASH_UTXOS spend: node accepts it in a
    // proposal, service refuses it by rule before any proposal runs.
    let sighash_utxos_tx =
        sign_p2pkh_sighash_utxos(refused_spend_with_fee(utxos_coin, value, fee), value);
    let utxos_proposal = proposal_block(
        &plain,
        vec![sighash_utxos_tx.clone()],
        plain.coinbasevalue + fee,
    )
    .unwrap();
    assert!(
        node.validate_block_proposal(&utxos_proposal).await.is_ok(),
        "SIGHASH_UTXOS transaction must be consensus-valid"
    );
    let err = handle
        .submit(vec![serialize(&sighash_utxos_tx)], Route::Local)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            p2poolv2_lib::out_of_band::service::Refused::Rules(ref reason)
                if reason.contains("SIGHASH_UTXOS")
        ),
        "{err:?}"
    );

    // Over 100 kB payload: refused by relay, accepted with dust and mined.
    let oversized = oversized_spend(oversized_coin, value, fee);
    assert!(serialize(&oversized).len() > 100_000);
    assert!(
        node.request::<serde_json::Value>(
            "sendrawtransaction",
            vec![json!(serialize_hex(&oversized))]
        )
        .await
        .is_err(),
        "the node took an oversized transaction"
    );
    handle
        .submit(vec![serialize(&dust)], Route::Local)
        .await
        .unwrap();
    received(&mut output).await;
    handle
        .submit(vec![serialize(&oversized)], Route::Local)
        .await
        .unwrap();
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected filled template with dust and oversized payloads");
    };
    assert_eq!(filled.coinbasevalue, plain.coinbasevalue + fee * 2);
    submit_block(
        &node,
        &next,
        coinbase(
            next.height,
            vec![TxOut {
                value: Amount::from_sat(filled.coinbasevalue),
                script_pubkey: burn_script(),
            }],
        ),
        filled.decode_transactions().unwrap(),
    )
    .await;
    let dust_out = call(
        &node,
        "gettxout",
        vec![
            json!(dust.compute_txid().to_string()),
            json!(0),
            json!(false),
        ],
    )
    .await;
    assert_eq!(dust_out["confirmations"], 1);
    let oversized_out = call(
        &node,
        "gettxout",
        vec![
            json!(oversized.compute_txid().to_string()),
            json!(0),
            json!(false),
        ],
    )
    .await;
    assert_eq!(oversized_out["confirmations"], 1);

    // Envelope burned output never enters UTXO set, and bytes arriving after
    // the next block miss their deadline.
    let late_payload = refused_spend_with_fee(bad_coin, value, fee);
    let next = next_block(&node).await;
    let commit = commit_to(&late_payload, commit_coin, value, next.height);
    call(
        &node,
        "sendrawtransaction",
        vec![json!(serialize_hex(&commit))],
    )
    .await;
    mine(&node, 1).await;
    let burned_out = call(
        &node,
        "gettxout",
        vec![
            json!(commit.compute_txid().to_string()),
            json!(0),
            json!(false),
        ],
    )
    .await;
    assert!(
        burned_out.is_null(),
        "burned OP_RETURN entered the UTXO set"
    );
    let change_out = call(
        &node,
        "gettxout",
        vec![
            json!(commit.compute_txid().to_string()),
            json!(1),
            json!(false),
        ],
    )
    .await;
    assert_eq!(change_out["confirmations"], 1);

    // Mine one more block without the payload so the commit expires.
    mine(&node, 1).await;
    let next = next_block(&node).await;
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next)),
        })
        .await
        .unwrap();
    received(&mut output).await;
    let err = handle
        .submit(vec![serialize(&late_payload)], Route::Envelope)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            p2poolv2_lib::out_of_band::service::Refused::Envelope(_)
        ),
        "{err:?}"
    );
}

/// As far as their size tells, the unlocking scripts of one payload may run
/// 1,530 SigChecks, more than its small block may in all. They run none, and
/// the node's check of the whole block says so: it is mined beside a payload
/// that needs no such check.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_mines_large_scripts_in_a_small_block() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let redeem = Builder::new()
        .push_opcode(OP_DROP)
        .push_opcode(OP_TRUE)
        .into_script();
    let mut locks = vec![ScriptBuf::new_p2sh(&redeem.script_hash()); 5];
    locks.push(anyone_can_spend());
    let (coins, value) = many_coins(&node, locks).await;
    let (small_coin, large_coins) = coins.split_last().unwrap();

    let (handle, input, mut output) = start_service(None);
    let next = next_block(&node).await;
    let plain = Arc::new(template_on(&next));
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&plain),
        })
        .await
        .unwrap();
    received(&mut output).await;

    let small = refused_spend(*small_coin, value);
    let dropped = PushBytesBuf::try_from(vec![0x6f; 9_900]).unwrap();
    let unlock = Builder::new()
        .push_slice(dropped)
        .push_slice(PushBytesBuf::try_from(redeem.into_bytes()).unwrap())
        .into_script();
    let fee = fee_for(value);
    let mut large = spend(
        large_coins[0],
        vec![
            data_output(),
            TxOut {
                value: Amount::from_sat(5 * value - fee),
                script_pubkey: anyone_can_spend(),
            },
        ],
    );
    large.input = large_coins
        .iter()
        .map(|&previous_output| TxIn {
            previous_output,
            script_sig: unlock.clone(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        })
        .collect();
    for payload in [&small, &large] {
        handle
            .submit(vec![serialize(payload)], Route::Local)
            .await
            .unwrap();
    }
    received(&mut output).await;
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected a job with both payloads");
    };
    assert_eq!(filled.coinbasevalue, plain.coinbasevalue + 2 * fee);
    mine_job(&node, &next, &filled, None).await;
    for payload in [&small, &large] {
        let change = call(
            &node,
            "gettxout",
            vec![
                json!(payload.compute_txid().to_string()),
                json!(1),
                json!(false),
            ],
        )
        .await;
        assert_eq!(change["confirmations"], 1);
    }
}

/// A spend of `coin`, worth `value`, with `data` bytes of data, paying `fee`.
fn data_spend(coin: OutPoint, value: u64, data: usize, fee: u64) -> Transaction {
    let data = PushBytesBuf::try_from(vec![0x6f; data]).unwrap();
    spend(
        coin,
        vec![
            TxOut {
                value: Amount::ZERO,
                script_pubkey: Builder::new()
                    .push_opcode(OP_RETURN)
                    .push_slice(data)
                    .into_script(),
            },
            TxOut {
                value: Amount::from_sat(value - fee),
                script_pubkey: anyone_can_spend(),
            },
        ],
    )
}

/// The most coins [`paid_in_one_block`] is asked for: its coinbase stays under
/// the 1,000,000 bytes a transaction may have.
const MOST_COINS_OF_A_BLOCK: usize = 29_000;

/// The largest fee one of `coins` public transactions pays when the first
/// of them is at an index that is a multiple of 1,000, as each chunk in
/// [`takes_the_place_of_the_cheapest`] is.
fn largest_public_fee(data: usize, coins: usize) -> u64 {
    (data + coins.min(1_000).saturating_sub(1)) as u64
}

/// Whether a block reward of `reward` satoshis, split into `coins` equal
/// coins, is enough for the public transactions: the dearest pays
/// [`largest_public_fee`], which [`data_spend`] subtracts from its coin.
fn reward_covers_public_fees(reward: u64, data: usize, coins: usize) -> bool {
    coins == 0 || reward / coins as u64 >= largest_public_fee(data, coins)
}

#[test]
fn reward_covers_public_fees_at_its_exact_limit() {
    // The 32 MB block test splits a block into 29,000 coins whose fees reach
    // 119 + 999 satoshis: 32,422,000 satoshis is exactly enough.
    assert_eq!(largest_public_fee(119, MOST_COINS_OF_A_BLOCK), 1_118);
    assert!(!reward_covers_public_fees(
        32_421_999,
        119,
        MOST_COINS_OF_A_BLOCK
    ));
    assert!(reward_covers_public_fees(
        32_422_000,
        119,
        MOST_COINS_OF_A_BLOCK
    ));
    assert!(reward_covers_public_fees(
        32_422_001,
        119,
        MOST_COINS_OF_A_BLOCK
    ));
    // The small block test splits it into three coins whose fees reach
    // 60,000 + 2 satoshis: 180,006 satoshis is exactly enough.
    assert_eq!(largest_public_fee(60_000, 3), 60_002);
    assert!(!reward_covers_public_fees(180_005, 60_000, 3));
    assert!(reward_covers_public_fees(180_006, 60_000, 3));
}

/// A block of `size_limit` bytes and `sig_checks` that public transactions,
/// each with `data` bytes of data, fill, as in a flood of them: the cheapest
/// make way for a held one with `held_data` bytes that pays more, the others
/// stay, and the node takes the block.
async fn takes_the_place_of_the_cheapest(
    size_limit: u64,
    sig_checks: u64,
    data: usize,
    held_data: usize,
) {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (held_coins, held_value) = paid_in_one_block(&node, vec![anyone_can_spend()]).await;
    let fee = fee_for(held_value);
    let payload = data_spend(held_coins[0], held_value, held_data, fee);
    let size = serialize(&data_spend(held_coins[0], held_value, data, fee)).len();
    // The node keeps some bytes of a block for the coinbase.
    let count = (usize::try_from(size_limit).unwrap() - 2_000) / size;
    let coins = count.clamp(1, MOST_COINS_OF_A_BLOCK);
    assert!(
        reward_covers_public_fees(held_value, data, coins),
        "the block reward of {held_value} satoshis is too small for the public fees this test pays: {coins} coins per block gives each coin {} satoshis, below the fee of {} satoshis one of them pays",
        held_value / coins as u64,
        largest_public_fee(data, coins),
    );
    let mut public: Vec<(Transaction, u64)> = Vec::with_capacity(count);
    while public.len() < count {
        let coins = (count - public.len()).min(MOST_COINS_OF_A_BLOCK);
        let (coins, value) = paid_in_one_block(&node, vec![anyone_can_spend(); coins]).await;
        assert!(
            value >= largest_public_fee(data, coins.len()),
            "the block reward is too small for the public fees this test pays: {} coins give each coin {value} satoshis, below the fee of {} satoshis one of them pays",
            coins.len(),
            largest_public_fee(data, coins.len()),
        );
        for coin in coins {
            // A satoshi for each byte of data, and up to 999 more.
            let fee = (data + public.len() % 1_000) as u64;
            public.push((data_spend(coin, value, data, fee), fee));
        }
    }
    mine(&node, 100).await;

    let (handle, input, mut output) = start_service(None);
    let next = next_block(&node).await;
    let mut full = template_on(&next);
    full.sizelimit = size_limit;
    full.sigoplimit = sig_checks;
    full.coinbasevalue += public.iter().map(|(_, fee)| fee).sum::<u64>();
    let listed = public.iter().map(|(transaction, fee)| {
        let txid = transaction.compute_txid().to_string();
        TemplateTransaction {
            data: serialize_hex(transaction),
            txid: txid.clone(),
            hash: txid,
            depends: Vec::new(),
            fee: *fee,
            sigops: 0,
            weight: 0,
        }
    });
    full.transactions = listed.collect();
    full.transactions
        .sort_by_cached_key(|listed| ctor_key(&listed.txid.parse().unwrap()));
    let full = Arc::new(full);
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::clone(&full),
        })
        .await
        .unwrap();
    received(&mut output).await;
    handle
        .submit(vec![serialize(&payload)], Route::Local)
        .await
        .unwrap();
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected a job with the payload");
    };

    let listed: HashSet<String> = txids(&filled).into_iter().collect();
    let (stayed, gone): (Vec<_>, Vec<_>) = public
        .iter()
        .partition(|(transaction, _)| listed.contains(&transaction.compute_txid().to_string()));
    assert_eq!(listed.len(), stayed.len() + 1);
    let most_gone = gone.iter().map(|(_, fee)| *fee).max().unwrap();
    let least_stayed = stayed.iter().map(|(_, fee)| *fee).min().unwrap();
    assert!(most_gone <= least_stayed, "the cheapest make way");
    assert!(
        (gone.len() - 1) * size < serialize(&payload).len() + size,
        "no more of them than the payload needs"
    );
    let gone_fees: u64 = gone.iter().map(|(_, fee)| fee).sum();
    assert_eq!(filled.coinbasevalue, full.coinbasevalue + fee - gone_fees);
    mine_job(&node, &next, &filled, None).await;
    let change = |transaction: &Transaction| {
        let txid = json!(transaction.compute_txid().to_string());
        call(&node, "gettxout", vec![txid, json!(1), json!(false)])
    };
    assert_eq!(change(&payload).await["confirmations"], 1);
    assert_eq!(change(&stayed[0].0).await["confirmations"], 1);
    assert!(
        change(&gone[0].0).await.is_null(),
        "it waits for a next block"
    );
}

/// In a block as small as chipnet's.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_a_better_paid_one_goes_into_a_full_small_block() {
    takes_the_place_of_the_cheapest(200_000, 1_418, 60_000, 54_000).await;
}

/// In the smallest block mainnet has once it mines one a minute.
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_a_better_paid_one_goes_into_a_full_3_mb_block() {
    takes_the_place_of_the_cheapest(3_200_000, 22_695, 990_000, 890_000).await;
}

/// In a block as large as mainnet's, the node's own limit, full of small
/// transactions. An unoptimised build is too slow for the ten seconds a check
/// may take.
#[cfg(not(debug_assertions))]
#[tokio::test]
#[ignore = "needs a regtest node: set P2POOL_TEST_NODE_RPC_URL"]
async fn node_regtest_out_of_band_a_better_paid_one_goes_into_a_full_32_mb_block() {
    takes_the_place_of_the_cheapest(32_000_000, 226_950, 119, 900_000).await;
}

/// When a reorganisation takes a block carrying a mined payload off the
/// active chain, BCHN does not return the refused payload to its mempool,
/// and the service holds it again on the next template and mines it on the
/// new branch.
#[tokio::test]
#[ignore = "needs a BCHN regtest node that reorganises onto a branch submitted over submitblock"]
async fn reorg_regtest_out_of_band_reholds_mined_payload_after_reorg() {
    let node = regtest_node();
    let info = call(&node, "getblockchaininfo", Vec::new()).await;
    assert_eq!(info["chain"], "regtest");
    mine(&node, 1).await;
    let (coins, value) = many_coins(&node, vec![anyone_can_spend()]).await;
    let coin = coins[0];
    let fee = value / 4;

    let payload = refused_spend_with_fee(coin, value, fee);
    let (handle, input, mut output) = start_service(None);
    let next_a = next_block(&node).await;
    let anchor = next_a.previous;
    let reorg_height = next_a.height;
    let reorg_time = next_a.time;
    let reorg_bits = next_a.bits;

    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next_a)),
        })
        .await
        .unwrap();
    received(&mut output).await;

    handle
        .submit(vec![serialize(&payload)], Route::Local)
        .await
        .unwrap();
    let NotifyCmd::SendToAll { template: filled } = received(&mut output).await else {
        panic!("expected filled template");
    };
    assert_eq!(txids(&filled), vec![payload.compute_txid().to_string()]);
    submit_block(
        &node,
        &next_a,
        coinbase(
            next_a.height,
            vec![TxOut {
                value: Amount::from_sat(filled.coinbasevalue),
                script_pubkey: burn_script(),
            }],
        ),
        filled.decode_transactions().unwrap(),
    )
    .await;

    // Next tip sees the payload mined and clears it from held.
    let next_after = next_block(&node).await;
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next_after)),
        })
        .await
        .unwrap();
    received(&mut output).await;
    assert_eq!(handle.status().await.unwrap().held, 0);

    // Submit a two-block competing branch that reorganises the tip.
    let rival_one = build_side_block(anchor, reorg_height, reorg_time + 1, reorg_bits, "one");
    let rival_two = build_side_block(
        rival_one.block_hash(),
        reorg_height + 1,
        reorg_time + 2,
        reorg_bits,
        "two",
    );
    submit_side(&node, &rival_one).await;
    let verdict = call(&node, "submitblock", vec![json!(serialize_hex(&rival_two))]).await;
    assert!(verdict.is_null(), "node refused longer rival: {verdict}");
    let best = call(&node, "getbestblockhash", Vec::new()).await;
    assert_eq!(
        best.as_str(),
        Some(rival_two.block_hash().to_string().as_str())
    );

    let mempool = call(&node, "getrawmempool", Vec::new()).await;
    assert_eq!(mempool.as_array().unwrap().len(), 0);

    // The service re-holds the orphaned payload and places it in the new tip template.
    let next_new = next_block(&node).await;
    input
        .send(NotifyCmd::SendToAll {
            template: Arc::new(template_on(&next_new)),
        })
        .await
        .unwrap();
    received(&mut output).await;
    let NotifyCmd::SendToAll { template: refilled } = received(&mut output).await else {
        panic!("expected refilled template after reorg");
    };
    assert_eq!(txids(&refilled), vec![payload.compute_txid().to_string()]);
    assert_eq!(handle.status().await.unwrap().held, 1);

    submit_block(
        &node,
        &next_new,
        coinbase(
            next_new.height,
            vec![TxOut {
                value: Amount::from_sat(refilled.coinbasevalue),
                script_pubkey: burn_script(),
            }],
        ),
        refilled.decode_transactions().unwrap(),
    )
    .await;
    let confirmed = call(
        &node,
        "gettxout",
        vec![
            json!(payload.compute_txid().to_string()),
            json!(1),
            json!(false),
        ],
    )
    .await;
    assert_eq!(confirmed["confirmations"], 1);
}

/// A reorganisation can put the transaction that a held payload spends back
/// into the node's mempool. A block with the payload alone is invalid then, so
/// the payload stays held and out of the jobs until a block holds that
/// transaction again.
#[tokio::test]
#[ignore = "needs a BCHN regtest node that reorganises onto a branch submitted over submitblock"]
async fn reorg_regtest_out_of_band_waits_for_the_block_of_the_transaction_it_spends() {
    let node = regtest_node();
    mine(&node, 1).await;
    let (coins, value) = many_coins(&node, vec![anyone_can_spend()]).await;
    // The node relays this one and refuses the payload that spends it.
    let paying = spend(coins[0], vec![pays(value - 10_000)]);
    let payload = refused_spend(OutPoint::new(paying.compute_txid(), 0), value - 10_000);
    let before = next_block(&node).await;
    mine_job(&node, &before, &template_on(&before), Some(paying.clone())).await;

    let (handle, input, mut output) = start_service(None);
    let give = |next: &NextBlock| NotifyCmd::SendToAll {
        template: Arc::new(template_on(next)),
    };
    input.send(give(&next_block(&node).await)).await.unwrap();
    received(&mut output).await;
    handle
        .submit(vec![serialize(&payload)], Route::Local)
        .await
        .unwrap();
    received(&mut output).await;

    // A longer branch without the block that paid it.
    let mut parent = before.previous;
    for (index, tag) in ["first", "second"].into_iter().enumerate() {
        let index = index as u32;
        let height = before.height + u64::from(index);
        let block = build_side_block(parent, height, before.time + 1 + index, before.bits, tag);
        submit_side(&node, &block).await;
        parent = block.block_hash();
    }
    let mempool = call(&node, "getrawmempool", Vec::new()).await;
    assert_eq!(mempool, json!([paying.compute_txid().to_string()]));

    let next = next_block(&node).await;
    assert_eq!(next.previous, parent);
    input.send(give(&next)).await.unwrap();
    // The answer comes after all jobs of this template: the plain one alone.
    received(&mut output).await;
    let status = handle.status().await.unwrap();
    assert_eq!((status.held, status.in_work), (1, 0));
    assert!(output.try_recv().is_err());

    mine_job(&node, &next, &template_on(&next), Some(paying)).await;
    let next = next_block(&node).await;
    input.send(give(&next)).await.unwrap();
    received(&mut output).await;
    let NotifyCmd::SendToAll { template: job } = received(&mut output).await else {
        panic!("expected a job with the payload");
    };
    assert_eq!(txids(&job), vec![payload.compute_txid().to_string()]);
    mine_job(&node, &next, &job, None).await;
}
