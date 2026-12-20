// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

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

use crate::payout_tree_regtest_test::{
    NextBlock, burn_script, call, coinbase, mine, next_block, regtest_node, submit_block,
};
use bitcoin::absolute::LockTime;
use bitcoin::blockdata::opcodes::OP_TRUE;
use bitcoin::blockdata::opcodes::all::{OP_DROP, OP_RETURN};
use bitcoin::consensus::encode::{serialize, serialize_hex};
use bitcoin::hex::DisplayHex;
use bitcoin::script::{Builder, PushBytesBuf};
use bitcoin::transaction::Version;
use bitcoin::{
    Amount, BlockHash, Network, NetworkKind, OutPoint, PrivateKey, ScriptBuf, Sequence,
    Transaction, TxIn, TxOut, Txid, Witness,
};
use bitcoindrpc::BitcoinRpcConfig;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::bar::{BarSettings, Route};
use p2poolv2_lib::out_of_band::envelope::{EnvelopeSettings, Note, draw_key};
use p2poolv2_lib::out_of_band::held::DEFAULT_MAX_HELD_BYTES;
use p2poolv2_lib::out_of_band::kept::{DEFAULT_MAX_UNCHECKED_BYTES, DEFAULT_MAX_WAITING_BYTES};
use p2poolv2_lib::out_of_band::node::RpcOutOfBandNode;
use p2poolv2_lib::out_of_band::proof::{DEFAULT_PROOF_MESSAGE, DoubleSpendProof, send_proofs};
use p2poolv2_lib::out_of_band::rules::DEFAULT_MAX_INPUTS;
use p2poolv2_lib::out_of_band::service::{OutOfBandHandle, OutOfBandSettings, run_out_of_band};
use p2poolv2_lib::out_of_band::template::Room;
use p2poolv2_lib::shares::bch_trade::TradeKey;
use p2poolv2_lib::stratum::node_p2p_listener::network_magic;
use p2poolv2_lib::stratum::work::block_template::BlockTemplate;
use p2poolv2_lib::stratum::work::notify::NotifyCmd;
use p2poolv2_lib::test_utils::TRADE_SELLER_SECRET_KEY;
use serde_json::json;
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

/// A spend of `coin`, worth `value`, with a 1,000-byte data output that
/// default relay refuses, paying [`FEE`].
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
                value: Amount::from_sat(value - FEE),
                script_pubkey: anyone_can_spend(),
            },
        ],
    )
}

/// The template the node would serve on its tip, with no transactions.
fn template_on(next: &NextBlock) -> BlockTemplate {
    let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
    template.previousblockhash = next.previous.to_string();
    template.height = u32::try_from(next.height).unwrap();
    template.curtime = next.time;
    template.mintime = next.time;
    template.bits = format!("{:08x}", next.bits.to_consensus());
    template.coinbasevalue = next.coinbase_value;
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
    };
    let (handle, commands) = OutOfBandHandle::new();
    let (input, out_of_band_input) = mpsc::channel(16);
    let (out_of_band_output, output) = mpsc::channel(16);
    tokio::spawn(run_out_of_band(
        Arc::new(RpcOutOfBandNode::new(&rpc, &rpc).unwrap()),
        settings,
        out_of_band_input,
        out_of_band_output,
        commands,
        proofs,
    ));
    (handle, input, output)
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
    assert_eq!(accepted.id, first.compute_txid());
    assert_eq!(accepted.fee, FEE);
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
    assert_eq!(filled.coinbasevalue, plain.coinbasevalue + FEE);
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
    // Remembered in case a reorg takes the public spend out.
    assert_eq!(status.waiting, 1);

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
    let note = Note {
        id: payload.compute_txid(),
        size: u32::try_from(serialize(&payload).len()).unwrap(),
        expiry: u32::try_from(next.height).unwrap() + 10,
    };
    let burned = 100_000;
    let commit = spend(
        commit_coin,
        vec![
            TxOut {
                value: Amount::from_sat(burned),
                script_pubkey: note.script(),
            },
            TxOut {
                value: Amount::from_sat(value - burned - 10_000),
                script_pubkey: anyone_can_spend(),
            },
        ],
    );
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
    let spend_a = refused_spend(payload_coin, value);
    let spend_b = refused_spend(payload_coin, value - 5_000);
    let spend_c = refused_spend(payload_coin, value - 10_000);
    assert_ne!(spend_a.compute_txid(), spend_b.compute_txid());

    let next = next_block(&node).await;
    let burned = 100_000;
    let make_commit = |commit_coin: OutPoint, coin_value: u64, payload: &Transaction| {
        let note = Note {
            id: payload.compute_txid(),
            size: u32::try_from(serialize(payload).len()).unwrap(),
            expiry: u32::try_from(next.height).unwrap() + 10,
        };
        spend(
            commit_coin,
            vec![
                TxOut {
                    value: Amount::from_sat(burned),
                    script_pubkey: note.script(),
                },
                TxOut {
                    value: Amount::from_sat(coin_value - burned - 10_000),
                    script_pubkey: anyone_can_spend(),
                },
            ],
        )
    };
    let tx_commit_a = make_commit(commit_a, commit_value, &spend_a);
    let tx_commit_b = make_commit(commit_b, commit_value, &spend_b);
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
    let tx_commit_c = make_commit(commit_c, value, &spend_c);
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
    let note = Note {
        id: payload.compute_txid(),
        size: u32::try_from(serialize(&payload).len()).unwrap(),
        expiry: u32::try_from(next.height).unwrap() + 10,
    };
    let burned = 100_000;
    let commit = spend(
        commit_coin,
        vec![
            TxOut {
                value: Amount::from_sat(burned),
                script_pubkey: note.script(),
            },
            TxOut {
                value: Amount::from_sat(commit_value - burned - 10_000),
                script_pubkey: anyone_can_spend(),
            },
        ],
    );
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
