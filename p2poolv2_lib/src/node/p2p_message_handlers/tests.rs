use super::*;
use crate::config::{BitcoinCashNetwork, Chain};
use crate::node::SwarmSend;
use crate::node::messages::{GetShareHeaders, InventoryMessage};
use crate::node::organise_worker::create_candidate_changed_signal;
use crate::node::p2p_message_handlers::receivers::block_receiver::{
    BlockReceiver, BlockReceiverEvent, ReceiveOutcome, create_block_receiver_channel,
};
use crate::node::request_response_handler::block_fetcher::BlockFetcherHandle;
use crate::node::request_response_handler::block_fetcher::create_block_fetcher_channel;
use crate::node::request_response_handler::block_fetcher::{BlockFetcher, BlockFetcherEvent};
use crate::node::validation_worker::ValidationSender;
use crate::node::validation_worker::create_validation_channel;
#[mockall_double::double]
use crate::pool_difficulty::PoolDifficulty;
use crate::shares::bch_asert::tests::{MAINNET_PAIRS, header};
use crate::shares::bch_headers::{BchHeaderRules, KnownBchHeader};
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::share_block::Txids;
use crate::shares::validation::{
    DefaultShareValidator, MAX_FUTURE_TIME_SECS, MockDefaultShareValidator, ValidationError,
};
use crate::shares::weak::PrunedWeakShares;
use crate::store::HeaderSyncRefusal;
use crate::store::block_tx_metadata::{BlockMetadata, ChainMembership, Status};
use crate::test_utils::setup_header_chain_validation_mocks;
use crate::test_utils::share_header_batch_with_empty_branches;
use crate::test_utils::{
    TestShareBlockBuilder, test_coinbase_transaction, test_weak_share_on,
    valid_share_block_from_fixture,
};
use crate::utils::time_provider::{TestTimeProvider, TimeProvider};
use bitcoin::hashes::Hash as _;
use bitcoin::{Address, BlockHash, CompactTarget, Network, PubkeyHash, Txid};
use mockall::predicate::*;
use p2poolv2_wallet::payout_address::PayoutAddress;
use p2poolv2_wallet::share_owner::ShareOwner;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;
use tokio::sync::oneshot;

/// Create test block fetcher, validation, and block receiver handles for handle_response tests.
fn test_handles() -> (BlockFetcherHandle, ValidationSender, BlockReceiverHandle) {
    let (block_fetcher_tx, _) = create_block_fetcher_channel();
    let (validation_tx, _) = create_validation_channel();
    let (block_receiver_handle, _) = create_block_receiver_channel();
    (block_fetcher_tx, validation_tx, block_receiver_handle)
}

#[tokio::test]
async fn test_handle_request_getheaders() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let response_channel = 1u32;
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    // Mock the response headers
    let block1 = TestShareBlockBuilder::new().build();
    let block2 = TestShareBlockBuilder::new().build();

    let block_hashes = vec![block1.block_hash()];
    let stop_block_hash = block2.block_hash();

    let response_headers = vec![block1.header.clone(), block2.header.clone()];

    chain_store_handle
        .expect_get_headers_after()
        .returning(move |_, _, _, _| Ok(response_headers.clone()));

    chain_store_handle
        .expect_get_template_merkle_branches()
        .returning(|_| Ok(Vec::new()));

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::GetShareHeaders(GetShareHeaders::new(
            block_hashes,
            stop_block_hash,
            None,
        )),
        chain_store_handle,
        response_channel,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;
    assert!(result.is_ok());

    // Verify swarm message
    if let Some(SwarmSend::Response(channel, Message::ShareHeaders(headers))) =
        swarm_rx.recv().await
    {
        assert_eq!(channel, response_channel);
        assert_eq!(
            headers.headers().to_vec(),
            vec![block1.header, block2.header]
        );
    } else {
        panic!("Expected SwarmSend::Response with ShareHeaders message");
    }
}

#[tokio::test]
async fn test_handle_get_share_blocks() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let (response_channel, _response_channel_rx) = oneshot::channel::<Message>();
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    // Create test blocks that will be returned
    let block1 = TestShareBlockBuilder::new().build();
    let block2 = TestShareBlockBuilder::new().build();

    let block_hashes: Vec<BlockHash> = vec![block1.block_hash(), block2.block_hash()];
    let stop_block_hash = block2.block_hash();

    // Set up mock expectations
    chain_store_handle
        .expect_get_blockhashes_for_locator()
        .returning(move |_, _, _| Ok(vec![block1.block_hash(), block2.block_hash()]));

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::GetShareBlocks(block_hashes.clone(), stop_block_hash),
        chain_store_handle,
        response_channel,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;

    assert!(result.is_ok());

    // Verify swarm message
    if let Some(SwarmSend::Response(_, Message::Inventory(InventoryMessage::BlockHashes(hashes)))) =
        swarm_rx.recv().await
    {
        assert_eq!(hashes, block_hashes);
    } else {
        panic!("Expected SwarmSend::Response with Inventory message");
    }
}

#[tokio::test]
async fn test_handle_request_inventory_for_blocks() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let (response_channel_tx, _response_channel_rx) = oneshot::channel::<Message>();
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let block_hash1 = "0000000000000000000000000000000000000000000000000000000000000001"
        .parse::<BlockHash>()
        .unwrap();
    let block_hash2 = "0000000000000000000000000000000000000000000000000000000000000002"
        .parse::<BlockHash>()
        .unwrap();

    let block_hashes = vec![block_hash1, block_hash2];
    let missing = vec![block_hash1];

    chain_store_handle.expect_is_current().returning(|| true);
    chain_store_handle
        .expect_get_missing_blockhashes()
        .returning(move |_| missing.clone());
    chain_store_handle
        .expect_build_locator()
        .return_once(|_| Ok(vec![BlockHash::all_zeros()]));

    let inventory = InventoryMessage::BlockHashes(block_hashes);

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::Inventory(inventory),
        chain_store_handle,
        response_channel: response_channel_tx,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;
    assert!(result.is_ok());

    if let Some(SwarmSend::Response(_, Message::Ack)) = swarm_rx.recv().await {
    } else {
        panic!("Expected SwarmSend::Response with Ack message");
    }

    if let Some(SwarmSend::Request(sent_peer, Message::GetShareHeaders(_))) = swarm_rx.recv().await
    {
        assert_eq!(sent_peer, peer_id);
    } else {
        panic!("Expected SwarmSend::Request with GetShareHeaders message");
    }

    assert!(
        swarm_rx.try_recv().is_err(),
        "No additional messages expected"
    );
}

#[tokio::test]
async fn test_handle_request_inventory_for_txns() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let (response_channel_tx, _response_channel_rx) = oneshot::channel::<Message>();
    let chain_store_handle = ChainStoreHandle::default();
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let tx_hashes: Vec<bitcoin::Txid> = vec![
        "0000000000000000000000000000000000000000000000000000000000000001"
            .parse()
            .unwrap(),
        "0000000000000000000000000000000000000000000000000000000000000002"
            .parse()
            .unwrap(),
    ];
    let inventory = InventoryMessage::TransactionHashes(Txids(tx_hashes));

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::Inventory(inventory),
        chain_store_handle,
        response_channel: response_channel_tx,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;
    assert!(result.is_ok());

    if let Some(SwarmSend::Response(_, Message::Ack)) = swarm_rx.recv().await {
    } else {
        panic!("Expected SwarmSend::Response with Ack message");
    }

    assert!(
        swarm_rx.try_recv().is_err(),
        "No additional messages expected for TransactionHashes inventory"
    );
}

#[tokio::test]
async fn test_handle_request_not_found_is_acked() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let (response_channel_tx, _response_channel_rx) = oneshot::channel::<Message>();
    let chain_store_handle = ChainStoreHandle::default();
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::NotFound(GetData::Block(BlockHash::all_zeros())),
        chain_store_handle,
        response_channel: response_channel_tx,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;

    assert!(result.is_ok());
    assert!(
        matches!(
            swarm_rx.try_recv(),
            Ok(SwarmSend::Response(_, Message::Ack))
        ),
        "answered, so the peer's stream closes now, not at its timeout"
    );
}

/// The `Ack` to a `NotFound` request that cannot reach the swarm is an
/// error, as for every other answer.
#[tokio::test]
async fn test_handle_request_not_found_ack_fails_on_a_closed_swarm_channel() {
    let (swarm_tx, swarm_rx) = mpsc::channel(32);
    drop(swarm_rx);
    let (response_channel_tx, _response_channel_rx) = oneshot::channel::<Message>();
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let ctx = RequestContext {
        peer: libp2p::PeerId::random(),
        request: Message::NotFound(GetData::Block(BlockHash::all_zeros())),
        chain_store_handle: ChainStoreHandle::default(),
        response_channel: response_channel_tx,
        swarm_tx,
        time_provider: TestTimeProvider::new(SystemTime::now()),
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle,
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    assert!(handle_request(ctx).await.is_err());
}

#[tokio::test]
async fn test_handle_request_get_data_for_block_confirmed() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let response_channel = 1u32;
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let block = TestShareBlockBuilder::new().build();
    let block_hash = block.block_hash();
    let expected_block = block.clone();

    chain_store_handle
        .expect_get_share()
        .returning(move |_| Some(block.clone()));
    chain_store_handle
        .expect_is_confirmed_or_confirmed_uncle()
        .returning(|_| true);

    let get_data = GetData::Block(block_hash);

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::GetData(get_data),
        chain_store_handle,
        response_channel,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;
    assert!(result.is_ok());

    if let Some(SwarmSend::Response(channel, Message::ShareBlock(share_block, _))) =
        swarm_rx.recv().await
    {
        assert_eq!(channel, response_channel);
        assert_eq!(share_block, expected_block);
    } else {
        panic!("Expected SwarmSend::Response with ShareBlock message");
    }
}

#[tokio::test]
async fn test_handle_request_get_data_for_block_not_found() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let response_channel = 1u32;
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let block_hash = "0000000000000000000000000000000000000000000000000000000000000001"
        .parse::<BlockHash>()
        .unwrap();

    chain_store_handle.expect_get_share().returning(|_| None);

    let get_data = GetData::Block(block_hash);

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::GetData(get_data),
        chain_store_handle,
        response_channel,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;
    assert!(result.is_ok());

    if let Some(SwarmSend::Response(channel, Message::NotFound(GetData::Block(hash)))) =
        swarm_rx.recv().await
    {
        assert_eq!(channel, response_channel);
        assert_eq!(hash, block_hash);
    } else {
        panic!("Expected SwarmSend::Response with NotFound message");
    }
}

#[tokio::test]
async fn test_handle_request_get_data_for_txn_answers_not_found() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let (response_channel_tx, _response_channel_rx) = oneshot::channel::<Message>();
    let chain_store_handle = ChainStoreHandle::default();
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    // Test GetData message with txid
    let txid = "0000000000000000000000000000000000000000000000000000000000000001"
        .parse()
        .unwrap();
    let get_data = GetData::Txid(txid);

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::GetData(get_data),
        chain_store_handle,
        response_channel: response_channel_tx,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;

    assert!(result.is_ok());
    match swarm_rx.try_recv() {
        Ok(SwarmSend::Response(_, Message::NotFound(GetData::Txid(not_found)))) => {
            assert_eq!(not_found, txid);
        }
        other => panic!("Expected NotFound(Txid) response, got: {other:?}"),
    }
}

/// The `NotFound` to a `GetData::Txid` that cannot reach the swarm is an
/// error, as for every other answer.
#[tokio::test]
async fn test_handle_request_get_data_for_txn_fails_on_a_closed_swarm_channel() {
    let (swarm_tx, swarm_rx) = mpsc::channel(32);
    drop(swarm_rx);
    let (response_channel_tx, _response_channel_rx) = oneshot::channel::<Message>();
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let ctx = RequestContext {
        peer: libp2p::PeerId::random(),
        request: Message::GetData(GetData::Txid(Txid::all_zeros())),
        chain_store_handle: ChainStoreHandle::default(),
        response_channel: response_channel_tx,
        swarm_tx,
        time_provider: TestTimeProvider::new(SystemTime::now()),
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle,
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    assert!(handle_request(ctx).await.is_err());
}

#[tokio::test]
async fn test_handle_request_transaction() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let (response_channel_tx, _response_channel_rx) = oneshot::channel::<Message>();
    let chain_store_handle = ChainStoreHandle::default();
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    // Create a test transaction
    let transaction = test_coinbase_transaction(1);

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::Transaction(transaction),
        chain_store_handle,
        response_channel: response_channel_tx,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;

    assert!(result.is_ok());
}

#[tokio::test]
async fn test_handle_request_share_headers() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let (response_channel_tx, _response_channel_rx) = oneshot::channel::<Message>();
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    // Create test share headers
    let block1 = TestShareBlockBuilder::new().build();
    let block2 = TestShareBlockBuilder::new().build();

    let share_headers = vec![block1.header.clone(), block2.header.clone()];

    // Set up mock expectations for processing headers
    chain_store_handle
        .expect_get_headers_for_locator()
        .returning(|_, _, _| Ok(vec![]));
    chain_store_handle
        .expect_get_template_merkle_branches()
        .returning(|_| Ok(Vec::new()));

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::ShareHeaders(share_header_batch_with_empty_branches(share_headers)),
        chain_store_handle,
        response_channel: response_channel_tx,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle: block_receiver_handle.clone(),
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;

    assert!(result.is_ok());
}

#[tokio::test]
async fn test_handle_request_share_block_sends_ack_and_processes() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let response_channel = 1u32;
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let share_block = valid_share_block_from_fixture();

    // Block already confirmed -- simplest path through handle_share_block
    chain_store_handle
        .expect_share_block_exists()
        .returning(|_| true);
    chain_store_handle
        .expect_is_block_confirmed()
        .returning(|_| true);
    // Chain not current, so request_headers_for_missing_blocks is a no-op
    chain_store_handle.expect_is_current().returning(|| false);

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::ShareBlock(share_block, Vec::new()),
        chain_store_handle,
        response_channel,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle,
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;
    assert!(result.is_ok());

    let ack_message = swarm_rx.recv().await.unwrap();
    match ack_message {
        SwarmSend::Response(channel, Message::Ack) => {
            assert_eq!(channel, 1u32);
        }
        _ => panic!("Expected SwarmSend::Response with Ack"),
    }

    assert!(
        swarm_rx.try_recv().is_err(),
        "No additional messages expected"
    );
}

#[tokio::test]
async fn test_handle_request_share_block_missing_parent_sends_getheaders() {
    let peer_id = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let response_channel = 5u32;
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    let time_provider = TestTimeProvider::new(SystemTime::now());
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let share_block = valid_share_block_from_fixture();
    let parent_hash = share_block.header.prev_share_blockhash;

    // Block already confirmed -- simplest path through handle_share_block
    chain_store_handle
        .expect_share_block_exists()
        .returning(|_| true);
    chain_store_handle
        .expect_is_block_confirmed()
        .returning(|_| true);

    // Chain is current and parent is missing -- should trigger getheaders
    chain_store_handle.expect_is_current().returning(|| true);
    let missing = vec![parent_hash];
    chain_store_handle
        .expect_get_missing_blockhashes()
        .with(eq(vec![parent_hash]))
        .returning(move |_| missing.clone());
    chain_store_handle
        .expect_build_locator()
        .return_once(|_| Ok(vec![BlockHash::all_zeros()]));

    let ctx = RequestContext {
        peer: peer_id,
        request: Message::ShareBlock(share_block, Vec::new()),
        chain_store_handle,
        response_channel,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle,
        share_validator: Arc::new(MockDefaultShareValidator::default()),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    };

    let result = handle_request(ctx).await;
    assert!(result.is_ok());

    let ack_message = swarm_rx.recv().await.unwrap();
    match ack_message {
        SwarmSend::Response(channel, Message::Ack) => {
            assert_eq!(channel, 5u32);
        }
        _ => panic!("Expected SwarmSend::Response with Ack"),
    }

    let getheaders_message = swarm_rx.recv().await.unwrap();
    match getheaders_message {
        SwarmSend::Request(
            sent_peer,
            Message::GetShareHeaders(GetShareHeaders {
                locator,
                stop: stop_hash,
                ..
            }),
        ) => {
            assert_eq!(sent_peer, peer_id);
            assert_eq!(locator, vec![BlockHash::all_zeros()]);
            assert_eq!(stop_hash, BlockHash::all_zeros());
        }
        _ => panic!("Expected SwarmSend::Request with GetShareHeaders"),
    }

    assert!(
        swarm_rx.try_recv().is_err(),
        "No additional messages expected"
    );
}

/// Peer scoring under header-check forwarding. Every node relays a share
/// once its header checks out, before its body is validated, so a peer
/// relaying a share whose body later fails may only have forwarded it: the
/// request is acknowledged and succeeds, so the peer is kept, and the body's
/// verdict comes later from the validation worker, which disconnects no one
/// (`test_consensus_failure_reports_invalid_block_to_organise_worker`). A
/// share that fails the header check is relayed by no node, so only its
/// miner sends it, and it is refused as before: the request fails and the
/// peer's service disconnects the peer.
#[tokio::test]
async fn test_a_peer_relaying_a_share_whose_header_checks_out_is_kept_one_failing_it_is_refused() {
    let forwarder = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_share_block_exists()
        .returning(|_| false);
    chain_store_handle.expect_is_current().returning(|| false);
    let mut share_validator = MockDefaultShareValidator::default();
    share_validator
        .expect_validate_header_on_arrival()
        .returning(|_| Ok(()));
    share_validator
        .expect_validate_coinbase_proof()
        .returning(|_, _| Ok(()));
    share_validator
        .expect_validate_block_size()
        .returning(|_| Ok(()));
    share_validator
        .expect_validate_body_matches_header()
        .returning(|_| Ok(()));
    let (block_fetcher_handle, validation_tx, _) = test_handles();
    let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
    let block_receiver = tokio::spawn(async move {
        if let Some(BlockReceiverEvent::ShareBlockReceived { result_tx, .. }) =
            block_receiver_rx.recv().await
        {
            let _ = result_tx.send(Ok(ReceiveOutcome::Settled));
        }
    });

    let forwarded = handle_request(RequestContext {
        peer: forwarder,
        request: Message::ShareBlock(TestShareBlockBuilder::new().nonce(1).build(), Vec::new()),
        chain_store_handle,
        response_channel: 1u32,
        swarm_tx,
        time_provider: TestTimeProvider::new(SystemTime::now()),
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle,
        share_validator: Arc::new(share_validator),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    })
    .await;

    assert!(forwarded.is_ok(), "{}", forwarded.unwrap_err());
    block_receiver.await.unwrap();
    assert!(matches!(
        swarm_rx.recv().await,
        Some(SwarmSend::Response(1u32, Message::Ack))
    ));
    assert!(
        swarm_rx.recv().await.is_none(),
        "the forwarder must not be disconnected"
    );

    let miner = libp2p::PeerId::random();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_share_block_exists()
        .returning(|_| false);
    let mut share_validator = MockDefaultShareValidator::default();
    share_validator
        .expect_validate_header_on_arrival()
        .returning(|_| {
            Err(ValidationError::consensus(
                "Insufficient work: block hash does not meet share target",
            ))
        });
    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();

    let refused = handle_request(RequestContext {
        peer: miner,
        request: Message::ShareBlock(TestShareBlockBuilder::new().nonce(2).build(), Vec::new()),
        chain_store_handle,
        response_channel: 2u32,
        swarm_tx,
        time_provider: TestTimeProvider::new(SystemTime::now()),
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle,
        share_validator: Arc::new(share_validator),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    })
    .await;

    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("Invalid share header"),
        "a share failing the header check must fail the request"
    );
    assert!(matches!(
        swarm_rx.recv().await,
        Some(SwarmSend::Response(2u32, Message::Ack))
    ));
}

/// A peer that pushes a sound share dated 121 s ahead of this node's clock
/// is kept, as its clock may only run a little fast: the share is
/// acknowledged and dropped without reaching the block receiver, and the
/// request succeeds, so the peer's service does not disconnect it.
#[tokio::test]
async fn test_a_peer_pushing_a_sound_share_121_seconds_ahead_is_kept() {
    let share_block = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .payout_address(PayoutAddress::from(Address::p2pkh(
            PubkeyHash::from_byte_array([0x22; 20]),
            Network::Regtest,
        )))
        .bits(CompactTarget::from_consensus(0x2100_ffff))
        .build();
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_share_block_exists()
        .returning(|_| false);
    //* Chain not current, so request_headers_for_missing_blocks is a no-op
    chain_store_handle.expect_is_current().returning(|| false);
    let mut time_provider = TestTimeProvider::new(SystemTime::now());
    time_provider.set_since_epoch(u64::from(share_block.header.time) - (MAX_FUTURE_TIME_SECS + 1));
    let share_validator = DefaultShareValidator::with_time_provider(
        PoolDifficulty::default(),
        Arc::new(time_provider.clone()),
    )
    .for_chain(Chain::BitcoinCash)
    .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
    let (block_fetcher_handle, validation_tx, _) = test_handles();
    let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();

    let result = handle_request(RequestContext {
        peer: libp2p::PeerId::random(),
        request: Message::ShareBlock(share_block, Vec::new()),
        chain_store_handle,
        response_channel: 1u32,
        swarm_tx,
        time_provider,
        block_fetcher_handle,
        validation_tx,
        block_receiver_handle,
        share_validator: Arc::new(share_validator),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    })
    .await;

    assert!(result.is_ok(), "{}", result.unwrap_err());
    assert!(matches!(
        swarm_rx.recv().await,
        Some(SwarmSend::Response(1u32, Message::Ack))
    ));
    assert!(
        swarm_rx.recv().await.is_none(),
        "the peer must not be disconnected"
    );
    assert!(
        block_receiver_rx.try_recv().is_err(),
        "a share ahead of the clock is never buffered or stored"
    );
}

#[tokio::test]
async fn test_handle_response_share_headers() {
    let peer_id = libp2p::PeerId::random();
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());

    let mut mock_validator = MockDefaultShareValidator::default();

    mock_validator
        .expect_validate_uncles()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_share_version()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_on_arrival()
        .returning(|_| Ok(()));
    mock_validator
        .expect_validate_coinbase_proof()
        .returning(|_, _| Ok(()));
    mock_validator
        .expect_validate_header_timestamp()
        .returning(|_, _| Ok(()));
    let mut pool_difficulty = PoolDifficulty::default();
    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(|_| CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET));
    pool_difficulty
        .expect_target_ceiling()
        .return_const(CompactTarget::from_consensus(
            crate::shares::share_block::MAX_POOL_TARGET,
        ));
    mock_validator
        .expect_pool_difficulty()
        .return_const(pool_difficulty);

    chain_store_handle
        .expect_organise_header()
        .returning(|_| Ok(None));
    chain_store_handle
        .expect_header_sync_refusal()
        .returning(|_, _| HeaderSyncRefusal::None);

    chain_store_handle
        .expect_add_header_template_merkle_branches()
        .returning(|_| Ok(()));
    chain_store_handle
        .expect_find_fork_point_height()
        .returning(|_| Ok(Some(0)));
    chain_store_handle
        .expect_get_candidate_blocks_missing_data()
        .returning(|_| Ok(Vec::new()));
    setup_header_chain_validation_mocks(&mut chain_store_handle);

    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<oneshot::Sender<Message>>>(32);

    let mut header1 = TestShareBlockBuilder::new().build().header;
    header1.bits = CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    let mut header2 = TestShareBlockBuilder::new()
        .nonce(0xe9695792) // doesn't matter, as we don't compare block hash to target
        .build()
        .header;
    header2.bits = CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    header2.prev_share_blockhash = header1.block_hash();
    let share_headers = vec![header1, header2];

    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();
    let result = handle_response(
        peer_id,
        Message::ShareHeaders(share_header_batch_with_empty_branches(share_headers)),
        chain_store_handle,
        swarm_tx,
        block_fetcher_handle,
        validation_tx,
        &create_candidate_changed_signal(),
        block_receiver_handle,
        Arc::new(mock_validator),
    )
    .await;

    assert!(result.is_ok());
}

#[tokio::test]
async fn test_handle_response_not_found_notifies_block_fetcher() {
    let peer_id = libp2p::PeerId::random();
    let chain_store_handle = ChainStoreHandle::default();
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<oneshot::Sender<Message>>>(32);

    let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();
    let (validation_tx, _) = create_validation_channel();
    let (block_receiver_handle, _) = create_block_receiver_channel();

    let block_hash = BlockHash::all_zeros();
    let result = handle_response(
        peer_id,
        Message::NotFound(GetData::Block(block_hash)),
        chain_store_handle,
        swarm_tx,
        block_fetcher_handle,
        validation_tx,
        &create_candidate_changed_signal(),
        block_receiver_handle,
        Arc::new(MockDefaultShareValidator::default()),
    )
    .await;

    assert!(result.is_ok());

    let event = block_fetcher_rx
        .try_recv()
        .expect("Expected BlockNotDelivered event from NotFound handler");
    match event {
        BlockFetcherEvent::BlockNotDelivered {
            blockhash,
            peer_id: answering_peer,
        } => {
            assert_eq!(blockhash, block_hash);
            assert_eq!(
                answering_peer, peer_id,
                "the fetcher must know who had no body"
            );
        }
        other => panic!("Expected BlockNotDelivered, got: {other}"),
    }
}

/// A peer that answers `NotFound` for a block it was asked for does not end
/// the fetch: the running block fetcher asks the other share-chain peer at
/// once, instead of waiting for the next missing-body scan.
#[tokio::test]
async fn test_a_not_found_answer_sends_the_block_request_to_another_peer() {
    let peer_a = libp2p::PeerId::random();
    let peer_b = libp2p::PeerId::random();
    let block_hash = BlockHash::from_byte_array([7; 32]);
    let (block_fetcher_handle, block_fetcher_rx) = create_block_fetcher_channel();
    let (fetcher_swarm_tx, mut fetcher_swarm_rx) = mpsc::channel(32);
    let fetcher_task = tokio::spawn(BlockFetcher::new(block_fetcher_rx, fetcher_swarm_tx).run());
    block_fetcher_handle
        .send(BlockFetcherEvent::PeersUpdated(vec![peer_a, peer_b]))
        .await
        .unwrap();
    block_fetcher_handle
        .send(BlockFetcherEvent::FetchBlocks {
            blockhashes: vec![block_hash],
            peer_id: peer_a,
            use_peer: true,
        })
        .await
        .unwrap();
    assert!(matches!(
        fetcher_swarm_rx.recv().await,
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(_)))) if peer == peer_a
    ));

    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<oneshot::Sender<Message>>>(32);
    let (validation_tx, _) = create_validation_channel();
    let (block_receiver_handle, _) = create_block_receiver_channel();
    let result = handle_response(
        peer_a,
        Message::NotFound(GetData::Block(block_hash)),
        ChainStoreHandle::default(),
        swarm_tx,
        block_fetcher_handle.clone(),
        validation_tx,
        &create_candidate_changed_signal(),
        block_receiver_handle,
        Arc::new(MockDefaultShareValidator::default()),
    )
    .await;
    assert!(result.is_ok());

    let retry = tokio::time::timeout(Duration::from_secs(2), fetcher_swarm_rx.recv())
        .await
        .expect("the block must be asked of another peer, not dropped");
    match retry {
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
            assert_eq!(peer, peer_b);
            assert_eq!(hash, block_hash);
        }
        other => panic!("Expected GetData::Block to peer_b, got: {other:?}"),
    }
    drop(block_fetcher_handle);
    assert!(fetcher_task.await.unwrap().is_ok());
}

/// A bad copy pushed by a peer that was never asked for the block does not
/// end the fetch in flight to another: when the asked peer disconnects, the
/// running block fetcher asks the next one.
#[tokio::test]
async fn test_a_bad_copy_from_a_peer_not_asked_does_not_end_the_fetch() {
    let asked = libp2p::PeerId::random();
    let other = libp2p::PeerId::random();
    let pusher = libp2p::PeerId::random();
    let share_block = TestShareBlockBuilder::new().build();
    let block_hash = share_block.block_hash();
    let (block_fetcher_handle, block_fetcher_rx) = create_block_fetcher_channel();
    let (fetcher_swarm_tx, mut fetcher_swarm_rx) = mpsc::channel(32);
    let fetcher_task = tokio::spawn(BlockFetcher::new(block_fetcher_rx, fetcher_swarm_tx).run());
    block_fetcher_handle
        .send(BlockFetcherEvent::PeersUpdated(vec![asked, other]))
        .await
        .unwrap();
    block_fetcher_handle
        .send(BlockFetcherEvent::FetchBlocks {
            blockhashes: vec![block_hash],
            peer_id: asked,
            use_peer: true,
        })
        .await
        .unwrap();
    assert!(matches!(
        fetcher_swarm_rx.recv().await,
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(_)))) if peer == asked
    ));

    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_share_block_exists()
        .returning(|_| false);
    let mut share_validator = MockDefaultShareValidator::default();
    share_validator
        .expect_validate_header_on_arrival()
        .returning(|_| Ok(()));
    share_validator
        .expect_validate_coinbase_proof()
        .returning(|_, _| Ok(()));
    share_validator
        .expect_validate_block_size()
        .returning(|_| Ok(()));
    share_validator
        .expect_validate_body_matches_header()
        .returning(|_| {
            Err(ValidationError::consensus(
                "Share transactions root a does not match the header's b",
            ))
        });
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let (_, validation_tx, block_receiver_handle) = test_handles();
    let refused = handle_request(RequestContext {
        peer: pusher,
        request: Message::ShareBlock(share_block, Vec::new()),
        chain_store_handle,
        response_channel: 1u32,
        swarm_tx,
        time_provider: TestTimeProvider::new(SystemTime::now()),
        block_fetcher_handle: block_fetcher_handle.clone(),
        validation_tx,
        block_receiver_handle,
        share_validator: Arc::new(share_validator),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        notes: None,
    })
    .await;
    assert!(refused.is_err(), "the sender of a bad copy is disconnected");

    block_fetcher_handle
        .send(BlockFetcherEvent::PeerRemoved(asked))
        .await
        .unwrap();
    let retry = tokio::time::timeout(Duration::from_secs(2), fetcher_swarm_rx.recv())
        .await
        .expect("the fetch must outlive a bad copy from a peer that was not asked");
    match retry {
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
            assert_eq!(peer, other);
            assert_eq!(hash, block_hash);
        }
        other => panic!("Expected GetData::Block to the other peer, got: {other:?}"),
    }
    drop(block_fetcher_handle);
    assert!(fetcher_task.await.unwrap().is_ok());
}

/// A bad copy in answer to a block request does not end the fetch: the
/// running block fetcher asks the other share-chain peer at once.
#[tokio::test]
async fn test_a_bad_copy_from_the_asked_peer_sends_the_block_request_to_another() {
    let asked = libp2p::PeerId::random();
    let other = libp2p::PeerId::random();
    let share_block = TestShareBlockBuilder::new().build();
    let block_hash = share_block.block_hash();
    let (block_fetcher_handle, block_fetcher_rx) = create_block_fetcher_channel();
    let (fetcher_swarm_tx, mut fetcher_swarm_rx) = mpsc::channel(32);
    let fetcher_task = tokio::spawn(BlockFetcher::new(block_fetcher_rx, fetcher_swarm_tx).run());
    block_fetcher_handle
        .send(BlockFetcherEvent::PeersUpdated(vec![asked, other]))
        .await
        .unwrap();
    block_fetcher_handle
        .send(BlockFetcherEvent::FetchBlocks {
            blockhashes: vec![block_hash],
            peer_id: asked,
            use_peer: true,
        })
        .await
        .unwrap();
    assert!(matches!(
        fetcher_swarm_rx.recv().await,
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(_)))) if peer == asked
    ));

    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_share_block_exists()
        .returning(|_| false);
    let mut share_validator = MockDefaultShareValidator::default();
    share_validator
        .expect_validate_header_on_arrival()
        .returning(|_| Ok(()));
    share_validator
        .expect_validate_coinbase_proof()
        .returning(|_, _| Ok(()));
    share_validator
        .expect_validate_block_size()
        .returning(|_| Ok(()));
    share_validator
        .expect_validate_body_matches_header()
        .returning(|_| {
            Err(ValidationError::consensus(
                "Share transactions root a does not match the header's b",
            ))
        });
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<oneshot::Sender<Message>>>(32);
    let (_, validation_tx, block_receiver_handle) = test_handles();
    let refused = handle_response(
        asked,
        Message::ShareBlock(share_block, Vec::new()),
        chain_store_handle,
        swarm_tx,
        block_fetcher_handle.clone(),
        validation_tx,
        &create_candidate_changed_signal(),
        block_receiver_handle,
        Arc::new(share_validator),
    )
    .await;
    assert!(refused.is_err());

    let retry = tokio::time::timeout(Duration::from_secs(2), fetcher_swarm_rx.recv())
        .await
        .expect("the block must be asked of another peer, not dropped");
    match retry {
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
            assert_eq!(peer, other);
            assert_eq!(hash, block_hash);
        }
        other => panic!("Expected GetData::Block to the other peer, got: {other:?}"),
    }
    drop(block_fetcher_handle);
    assert!(fetcher_task.await.unwrap().is_ok());
}

/// A share that answers a block request with a Bitcoin Cash header failing
/// its check is not taken. Its sender stays connected, so the running block
/// fetcher must hear of it here to ask the other share-chain peer at once.
#[tokio::test]
async fn test_a_bad_carried_header_sends_the_block_request_to_another() {
    let asked = libp2p::PeerId::random();
    let other = libp2p::PeerId::random();
    let share_block = TestShareBlockBuilder::new().build();
    let block_hash = share_block.block_hash();
    let (block_fetcher_handle, block_fetcher_rx) = create_block_fetcher_channel();
    let (fetcher_swarm_tx, mut fetcher_swarm_rx) = mpsc::channel(32);
    let fetcher_task = tokio::spawn(BlockFetcher::new(block_fetcher_rx, fetcher_swarm_tx).run());
    block_fetcher_handle
        .send(BlockFetcherEvent::PeersUpdated(vec![asked, other]))
        .await
        .unwrap();
    block_fetcher_handle
        .send(BlockFetcherEvent::FetchBlocks {
            blockhashes: vec![block_hash],
            peer_id: asked,
            use_peer: true,
        })
        .await
        .unwrap();
    assert!(matches!(
        fetcher_swarm_rx.recv().await,
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(_)))) if peer == asked
    ));

    let known = KnownBchHeader {
        height: MAINNET_PAIRS[0].0,
        header: header(MAINNET_PAIRS[0].1),
        ticks: i64::from(MAINNET_PAIRS[0].0) * 600,
        next_interval: 600,
    };
    let mut forged = header(MAINNET_PAIRS[1].1);
    forged.nonce = forged.nonce.wrapping_add(1);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_get_bch_header()
        .returning(move |hash| Ok((known.block_hash() == *hash).then_some(known)));
    chain_store_handle.expect_add_bch_headers().never();
    chain_store_handle.expect_share_block_exists().never();
    let mut share_validator = MockDefaultShareValidator::default();
    share_validator
        .expect_bch_header_rules()
        .return_const(Some(BchHeaderRules::for_network(
            BitcoinCashNetwork::Mainnet,
        )));
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<oneshot::Sender<Message>>>(32);
    let (_, validation_tx, block_receiver_handle) = test_handles();
    let refused = handle_response(
        asked,
        Message::ShareBlock(share_block, vec![forged]),
        chain_store_handle,
        swarm_tx,
        block_fetcher_handle.clone(),
        validation_tx,
        &create_candidate_changed_signal(),
        block_receiver_handle,
        Arc::new(share_validator),
    )
    .await;
    assert!(refused.unwrap_err().to_string().contains("fails its check"));

    let retry = tokio::time::timeout(Duration::from_secs(2), fetcher_swarm_rx.recv())
        .await
        .expect("the block must be asked of another peer, not left to its timeout");
    match retry {
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
            assert_eq!(peer, other);
            assert_eq!(hash, block_hash);
        }
        other => panic!("Expected GetData::Block to the other peer, got: {other:?}"),
    }
    drop(block_fetcher_handle);
    assert!(fetcher_task.await.unwrap().is_ok());
}

/// A copy with its weak shares pruned, of a share inside this node's payout
/// depth, passes the arrival gates and is dropped by the running block
/// receiver. Its sender is kept, and the running block fetcher asks the
/// other share-chain peer, which may have the share whole.
#[tokio::test]
async fn test_a_pruned_copy_inside_the_payout_depth_sends_the_block_request_to_another() {
    let asked = libp2p::PeerId::random();
    let other = libp2p::PeerId::random();
    let mut share_block = TestShareBlockBuilder::new()
        .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
        .weak_shares(vec![test_weak_share_on(BlockHash::all_zeros(), 1)])
        .build();
    share_block.pruned_weak_shares = Some(PrunedWeakShares::of(&share_block.weak_shares));
    share_block.weak_shares.clear();
    let block_hash = share_block.block_hash();
    let (block_fetcher_handle, block_fetcher_rx) = create_block_fetcher_channel();
    let (fetcher_swarm_tx, mut fetcher_swarm_rx) = mpsc::channel(32);
    let fetcher_task = tokio::spawn(BlockFetcher::new(block_fetcher_rx, fetcher_swarm_tx).run());
    block_fetcher_handle
        .send(BlockFetcherEvent::PeersUpdated(vec![asked, other]))
        .await
        .unwrap();
    block_fetcher_handle
        .send(BlockFetcherEvent::FetchBlocks {
            blockhashes: vec![block_hash],
            peer_id: asked,
            use_peer: true,
        })
        .await
        .unwrap();
    assert!(matches!(
        fetcher_swarm_rx.recv().await,
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(_)))) if peer == asked
    ));

    let mut receiver_store = ChainStoreHandle::default();
    receiver_store
        .expect_get_candidate_tip_height()
        .returning(|| Ok(Some(100)));
    receiver_store.expect_get_block_metadata().returning(|_| {
        Ok(BlockMetadata {
            expected_height: Some(90),
            chain_work: bitcoin::Work::from_be_bytes([0u8; 32]),
            status: Status::HeaderValid,
            chain: ChainMembership::Candidate,
        })
    });
    let (validation_tx, _validation_rx) = create_validation_channel();
    let (block_receiver_handle, block_receiver_rx) = create_block_receiver_channel();
    let block_receiver = tokio::spawn(
        BlockReceiver::new(
            block_receiver_rx,
            Arc::new(MockDefaultShareValidator::default()),
            receiver_store,
            block_fetcher_handle.clone(),
            validation_tx.clone(),
        )
        .run(),
    );
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_share_block_exists()
        .returning(|_| false);
    let mut share_validator = MockDefaultShareValidator::default();
    share_validator
        .expect_validate_header_on_arrival()
        .returning(|_| Ok(()));
    share_validator
        .expect_validate_coinbase_proof()
        .returning(|_, _| Ok(()));
    share_validator
        .expect_validate_block_size()
        .returning(|_| Ok(()));
    share_validator
        .expect_validate_body_matches_header()
        .returning(|_| Ok(()));
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<oneshot::Sender<Message>>>(32);
    let dropped = handle_response(
        asked,
        Message::ShareBlock(share_block, Vec::new()),
        chain_store_handle,
        swarm_tx,
        block_fetcher_handle.clone(),
        validation_tx,
        &create_candidate_changed_signal(),
        block_receiver_handle,
        Arc::new(share_validator),
    )
    .await;
    assert!(dropped.is_ok(), "{}", dropped.unwrap_err());

    let retry = tokio::time::timeout(Duration::from_secs(2), fetcher_swarm_rx.recv())
        .await
        .expect("a whole copy must be asked of another peer");
    match retry {
        Some(SwarmSend::Request(peer, Message::GetData(GetData::Block(hash)))) => {
            assert_eq!(peer, other);
            assert_eq!(hash, block_hash);
        }
        other => panic!("Expected GetData::Block to the other peer, got: {other:?}"),
    }
    block_receiver.await.unwrap();
    drop(block_fetcher_handle);
    assert!(fetcher_task.await.unwrap().is_ok());
}

#[tokio::test]
async fn test_handle_response_inventory() {
    let peer_id = libp2p::PeerId::random();
    let chain_store_handle = ChainStoreHandle::default();
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<oneshot::Sender<Message>>>(32);

    let block_hashes = vec![
        "0000000000000000000000000000000000000000000000000000000000000001"
            .parse::<BlockHash>()
            .unwrap(),
    ];
    let inventory = InventoryMessage::BlockHashes(block_hashes);

    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();
    let result = handle_response(
        peer_id,
        Message::Inventory(inventory),
        chain_store_handle,
        swarm_tx,
        block_fetcher_handle,
        validation_tx,
        &create_candidate_changed_signal(),
        block_receiver_handle,
        Arc::new(MockDefaultShareValidator::default()),
    )
    .await;

    assert!(result.is_ok());
}

#[tokio::test]
async fn test_handle_response_unexpected_message() {
    let peer_id = libp2p::PeerId::random();
    let chain_store_handle = ChainStoreHandle::default();
    let (swarm_tx, _swarm_rx) = mpsc::channel::<SwarmSend<oneshot::Sender<Message>>>(32);

    let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();
    let result = handle_response(
        peer_id,
        Message::GetData(GetData::Block(BlockHash::all_zeros())),
        chain_store_handle,
        swarm_tx,
        block_fetcher_handle,
        validation_tx,
        &create_candidate_changed_signal(),
        block_receiver_handle,
        Arc::new(MockDefaultShareValidator::default()),
    )
    .await;

    assert!(result.is_ok());
}

/// Every out-of-band request has an answer, with the service and without
/// it: a request left without one would time out at the peer.
#[tokio::test]
async fn test_handle_request_out_of_band_always_answers() {
    use crate::node::messages::out_of_band::OutOfBandMessage;

    let peer_id = libp2p::PeerId::random();
    let (network, _news, _commands) = crate::out_of_band::test_support::notes_network(None);
    let mut task = network.task;
    let id = Txid::from_byte_array([7; 32]);
    let told = OutOfBandMessage::Inventory(vec![id]);
    for (request, answer, is_told) in [
        (
            OutOfBandMessage::GetNotes,
            Message::OutOfBand(OutOfBandMessage::Notes(Vec::new())),
            false,
        ),
        (
            OutOfBandMessage::GetPayload { id, offset: 0 },
            Message::OutOfBand(OutOfBandMessage::NotFound(id)),
            false,
        ),
        (told.clone(), Message::Ack, true),
    ] {
        for notes in [None, Some(network.handle.clone())] {
            let has_service = notes.is_some();
            let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
            let (block_fetcher_handle, validation_tx, block_receiver_handle) = test_handles();
            let ctx = RequestContext {
                peer: peer_id,
                request: Message::OutOfBand(request.clone()),
                chain_store_handle: ChainStoreHandle::default(),
                response_channel: 1u32,
                swarm_tx,
                time_provider: TestTimeProvider::new(SystemTime::now()),
                block_fetcher_handle,
                validation_tx,
                block_receiver_handle,
                share_validator: Arc::new(MockDefaultShareValidator::default()),
                share_transaction_pool: None,
                weak_share_tx: None,
                coinbase_rebuilder: None,
                notes,
            };
            handle_request(ctx).await.unwrap();
            match swarm_rx.try_recv() {
                Ok(SwarmSend::Response(1, response)) => assert_eq!(response, answer),
                other => panic!("{other:?}"),
            }
            let expected = if is_told && has_service {
                vec![(peer_id, told.clone())]
            } else {
                Vec::new()
            };
            assert_eq!(task.messages(), expected);
        }
    }
}
