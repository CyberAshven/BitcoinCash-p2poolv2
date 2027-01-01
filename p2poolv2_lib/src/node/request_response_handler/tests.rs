use super::*;
use crate::node::SwarmSend;
use crate::node::messages::{GetData, GetShareHeaders, InventoryMessage, Message};
use crate::node::p2p_message_handlers::receivers::block_receiver::create_block_receiver_channel;
use crate::node::request_sender::MockRequestSender;
#[mockall_double::double]
use crate::pool_difficulty::PoolDifficulty;
use crate::service::PeerHandle;
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::validation::MockDefaultShareValidator;
use crate::test_utils::{
    TestShareBlockBuilder, share_header_batch_with_empty_branches, valid_share_block_from_fixture,
};
use bitcoin::hashes::Hash as _;
use bitcoin::{BlockHash, CompactTarget};
use tokio::sync::mpsc;
use tokio::sync::oneshot;

type TestChannel = oneshot::Sender<Message>;

const TEST_RATE_LIMIT: u64 = 10;

fn build_test_handler(
    chain_store_handle: ChainStoreHandle,
    swarm_tx: mpsc::Sender<SwarmSend<TestChannel>>,
) -> RequestResponseHandler<TestChannel> {
    build_test_handler_with_validator(
        chain_store_handle,
        swarm_tx,
        Arc::new(MockDefaultShareValidator::default()),
    )
}

fn build_test_handler_with_validator(
    chain_store_handle: ChainStoreHandle,
    swarm_tx: mpsc::Sender<SwarmSend<TestChannel>>,
    share_validator: Arc<dyn ShareValidator + Send + Sync>,
) -> RequestResponseHandler<TestChannel> {
    let (handler, response_worker_rx) =
        build_test_handler_parts(chain_store_handle, swarm_tx, share_validator);
    // Drain the response worker channel so dispatch_response's try_send
    // succeeds in tests that only assert the dispatch result.
    tokio::spawn(async move {
        let mut response_worker_rx = response_worker_rx;
        while response_worker_rx.recv().await.is_some() {}
    });
    handler
}

/// Build a handler and return the response worker receiver so a test can
/// assert what `dispatch_response` enqueues.
fn build_test_handler_parts(
    chain_store_handle: ChainStoreHandle,
    swarm_tx: mpsc::Sender<SwarmSend<TestChannel>>,
    share_validator: Arc<dyn ShareValidator + Send + Sync>,
) -> (
    RequestResponseHandler<TestChannel>,
    crate::node::response_worker::ResponseWorkerReceiver,
) {
    let (block_fetcher_tx, _block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    let (validation_tx, _validation_rx) =
        crate::node::validation_worker::create_validation_channel();
    let (block_receiver_handle, _block_receiver_rx) = create_block_receiver_channel();
    let (response_worker_handle, response_worker_rx) =
        crate::node::response_worker::create_response_worker_channel();
    let handler = RequestResponseHandler {
        peer_handles: HashMap::new(),
        peer_services: JoinSet::new(),
        max_requests_per_second: TEST_RATE_LIMIT,
        chain_store_handle,
        swarm_tx,
        block_fetcher_handle: block_fetcher_tx,
        validation_tx,
        block_receiver_handle,
        peer_block_knowledge: PeerBlockKnowledge::default(),
        share_validator,
        response_worker_handle,
        outbound_failures_total: 0,
        inbound_failures_total: 0,
        responses_dropped_total: 0,
        share_relay: Default::default(),
        share_transaction_pool: None,
        weak_share_tx: None,
        coinbase_rebuilder: None,
        handshaken: Default::default(),
        lookup_only: Default::default(),
        notes: None,
        takes_notes: Default::default(),
        dialed: HashSet::new(),
    };
    (handler, response_worker_rx)
}

#[tokio::test]
async fn test_dispatch_response_share_headers() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());

    chain_store_handle.expect_clone().returning(|| {
        let mut cloned = ChainStoreHandle::default();
        cloned
            .expect_carried_bch_headers()
            .returning(|_, _, _| Vec::new());
        cloned.expect_organise_header().returning(|_| Ok(None));
        cloned
            .expect_find_fork_point_height()
            .returning(|_| Ok(Some(0)));
        cloned
            .expect_get_candidate_blocks_missing_data()
            .returning(|_| Ok(Vec::new()));
        crate::test_utils::setup_header_chain_validation_mocks(&mut cloned);
        cloned
    });

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator
        .expect_validate_header_on_arrival()
        .returning(|_| Ok(()));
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

    let mut handler =
        build_test_handler_with_validator(chain_store_handle, swarm_tx, Arc::new(mock_validator));

    let peer_id = libp2p::PeerId::random();
    let mut header1 = TestShareBlockBuilder::new().build().header;
    header1.bits = CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    let mut header2 = TestShareBlockBuilder::new()
        .nonce(0xe9695792) // doesn't matter, as we don't compare block hash to target
        .build()
        .header;
    header2.bits = CompactTarget::from_consensus(crate::shares::share_block::MAX_POOL_TARGET);
    header2.prev_share_blockhash = header1.block_hash();
    let share_headers = vec![header1, header2];

    let result = handler.dispatch_response(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::ShareHeaders(share_header_batch_with_empty_branches(share_headers)),
    );

    assert!(result.is_ok());
}

#[tokio::test]
async fn test_dispatch_response_not_found() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle
        .expect_clone()
        .returning(ChainStoreHandle::default);

    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    let peer_id = libp2p::PeerId::random();

    let result = handler.dispatch_response(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::NotFound(GetData::Block(BlockHash::all_zeros())),
    );

    assert!(result.is_ok());
}

#[tokio::test]
async fn test_dispatch_response_inventory() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle
        .expect_clone()
        .returning(ChainStoreHandle::default);

    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    let peer_id = libp2p::PeerId::random();
    let block_hashes = vec![
        "0000000000000000000000000000000000000000000000000000000000000001"
            .parse::<BlockHash>()
            .unwrap(),
    ];
    let inventory = InventoryMessage::BlockHashes(block_hashes);

    let result = handler.dispatch_response(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::Inventory(inventory),
    );

    assert!(result.is_ok());
}

#[tokio::test]
async fn test_dispatch_response_unexpected_message() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle
        .expect_clone()
        .returning(ChainStoreHandle::default);

    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    let peer_id = libp2p::PeerId::random();
    let result = handler.dispatch_response(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::GetData(crate::node::messages::GetData::Block(BlockHash::all_zeros())),
    );

    assert!(result.is_ok());
}

#[tokio::test]
async fn test_dispatch_response_enqueues_to_worker() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle
        .expect_clone()
        .returning(ChainStoreHandle::default);
    let (mut handler, mut response_worker_rx) = build_test_handler_parts(
        chain_store_handle,
        swarm_tx,
        Arc::new(MockDefaultShareValidator::default()),
    );

    let peer_id = libp2p::PeerId::random();
    handler
        .dispatch_response(
            peer_id,
            ConnectionId::new_unchecked(1),
            Message::NotFound(GetData::Block(BlockHash::all_zeros())),
        )
        .unwrap();

    let event = response_worker_rx
        .try_recv()
        .expect("response handed to the worker, not processed on the driver");
    assert_eq!(event.peer, peer_id);
    assert!(matches!(event.response, Message::NotFound(_)));
}

/// The weak shares a relayed share lacked go to the share waiting for them,
/// not to the response worker; an answer no share waits for is dropped.
#[tokio::test]
async fn test_dispatch_response_hands_carried_weak_shares_to_the_waiting_share() {
    use crate::node::weak_share_fill::FillStart;
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let (mut handler, mut response_worker_rx) = build_test_handler_parts(
        ChainStoreHandle::default(),
        swarm_tx,
        Arc::new(MockDefaultShareValidator::default()),
    );
    let (pool_store, _temp_dir) = crate::test_utils::setup_test_chain_store_handle(true).await;
    let (pool, relay_rx) = crate::shares::weak_pool::WeakPool::new(pool_store);
    let network = crate::node::weak_share_worker::WeakShareNetwork::new(pool, relay_rx);
    let fill = network.events_tx.fill();
    handler.weak_share_tx = Some(network.events_tx);
    let peer_id = libp2p::PeerId::random();
    let share_hash = BlockHash::from_byte_array([7; 32]);
    let FillStart::Started(answer) = fill.start(share_hash, peer_id) else {
        panic!("the share starts waiting");
    };

    for response_share in [share_hash, BlockHash::from_byte_array([8; 32])] {
        handler
            .dispatch_response(
                peer_id,
                ConnectionId::new_unchecked(1),
                Message::CarriedWeakShares(response_share, Vec::new()),
            )
            .unwrap();
    }

    assert_eq!(answer.await.unwrap(), Vec::new());
    assert!(
        response_worker_rx.try_recv().is_err(),
        "carried weak shares never reach the response worker"
    );
}

#[tokio::test]
async fn test_dispatch_response_drops_when_worker_full() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle
        .expect_clone()
        .returning(ChainStoreHandle::default);
    let (mut handler, mut response_worker_rx) = build_test_handler_parts(
        chain_store_handle,
        swarm_tx,
        Arc::new(MockDefaultShareValidator::default()),
    );

    // Dispatch far more than the worker channel can hold, without draining
    // it. Every dispatch must return Ok without blocking (it is a try_send),
    // and the overflow must be dropped rather than queued.
    let peer_id = libp2p::PeerId::random();
    let mut dispatched = 0;
    while dispatched < 2000 {
        handler
            .dispatch_response(
                peer_id,
                ConnectionId::new_unchecked(1),
                Message::NotFound(GetData::Block(BlockHash::all_zeros())),
            )
            .expect("dispatch never blocks or errors, even when the worker is full");
        dispatched += 1;
    }

    let mut received = 0;
    while response_worker_rx.try_recv().is_ok() {
        received += 1;
    }
    assert!(
        received < dispatched,
        "some responses were dropped when the worker channel was full"
    );
    assert_eq!(
        handler.responses_dropped_total(),
        (dispatched - received) as u64,
        "every dropped response is counted"
    );
}

// A plain `#[test]` (not `#[tokio::test]`): dispatch_response must be callable
// with no runtime, which is only possible because it does not await -- the
// property that keeps the node event loop from blocking on swarm_tx.
#[test]
fn test_dispatch_response_is_synchronous() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle
        .expect_clone()
        .returning(ChainStoreHandle::default);
    let (mut handler, _response_worker_rx) = build_test_handler_parts(
        chain_store_handle,
        swarm_tx,
        Arc::new(MockDefaultShareValidator::default()),
    );

    let result = handler.dispatch_response(
        PeerId::random(),
        ConnectionId::new_unchecked(1),
        Message::NotFound(GetData::Block(BlockHash::all_zeros())),
    );
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_dispatch_request_disconnects_on_full_peer_channel() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle
        .expect_clone()
        .returning(ChainStoreHandle::default);
    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    // A capacity-1 peer channel whose receiver is kept alive (so sends fail
    // Full, not Closed). The first dispatch fills it; the second must
    // disconnect the peer via the request sender rather than await swarm_tx.
    let peer_id = PeerId::random();
    let (sender, _receiver) = mpsc::channel(1);
    handler
        .peer_handles
        .insert(peer_id, PeerHandle::new_for_test(sender));

    let mut request_sender = MockRequestSender::new();
    request_sender
        .expect_disconnect_peer()
        .times(1)
        .return_const(());

    let (channel_tx_first, _first) = oneshot::channel::<Message>();
    handler
        .dispatch_request(
            peer_id,
            ConnectionId::new_unchecked(1),
            Message::NotFound(GetData::Block(BlockHash::all_zeros())),
            channel_tx_first,
            &mut request_sender,
        )
        .unwrap();

    let (channel_tx_second, _second) = oneshot::channel::<Message>();
    handler
        .dispatch_request(
            peer_id,
            ConnectionId::new_unchecked(1),
            Message::NotFound(GetData::Block(BlockHash::all_zeros())),
            channel_tx_second,
            &mut request_sender,
        )
        .unwrap();
}

#[tokio::test]
async fn test_dispatch_request_calls_service() {
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());

    let block1 = TestShareBlockBuilder::new().build();
    let block2 = TestShareBlockBuilder::new().build();

    let block_hashes = vec![block1.block_hash()];
    let stop_block_hash = block2.block_hash();

    chain_store_handle.expect_clone().returning(|| {
        let mut mock = ChainStoreHandle::default();
        mock.expect_carried_bch_headers()
            .returning(|_, _, _| Vec::new());
        let headers = vec![
            TestShareBlockBuilder::new().build().header,
            TestShareBlockBuilder::new().build().header,
        ];
        mock.expect_get_headers_after()
            .returning(move |_, _, _, _| Ok(headers.clone()));
        mock.expect_get_template_merkle_branches()
            .returning(|_| Ok(Vec::new()));
        mock
    });

    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    let peer_id = PeerId::random();
    handler.add_peer(peer_id);
    let (response_tx, _response_rx) = oneshot::channel::<Message>();

    let result = handler.dispatch_request(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::GetShareHeaders(GetShareHeaders::new(block_hashes, stop_block_hash, None)),
        response_tx,
        &mut MockRequestSender::new(),
    );

    assert!(result.is_ok());

    // The per-peer task processes asynchronously, wait for response
    if let Some(SwarmSend::Response(_, Message::ShareHeaders(headers))) = swarm_rx.recv().await {
        assert_eq!(headers.len(), 2);
    } else {
        panic!("Expected SwarmSend::Response with ShareHeaders message");
    }
}

#[tokio::test]
async fn test_dispatch_request_creates_handle_on_the_fly() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle.expect_clone().returning(|| {
        let mut cloned = ChainStoreHandle::default();
        cloned
            .expect_carried_bch_headers()
            .returning(|_, _, _| Vec::new());
        cloned.expect_is_current().returning(|| true);
        cloned
            .expect_get_missing_blockhashes()
            .returning(|_| Vec::with_capacity(0));
        cloned
    });

    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    // Do NOT call add_peer -- dispatch_request should create the handle
    let peer_id = PeerId::random();
    let (channel_tx, _channel_rx) = oneshot::channel::<Message>();

    let result = handler.dispatch_request(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::Inventory(InventoryMessage::BlockHashes(vec![BlockHash::all_zeros()])),
        channel_tx,
        &mut MockRequestSender::new(),
    );
    assert!(result.is_ok());

    // Verify the handle was created
    assert!(handler.peer_handles.contains_key(&peer_id));
}

#[tokio::test]
async fn test_dispatch_request_removes_stale_handle_on_closed() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle
        .expect_clone()
        .returning(ChainStoreHandle::default);

    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    let peer_id = PeerId::random();

    // Create a channel where the receiver is immediately dropped,
    // simulating a task that has exited.
    let (sender, receiver) = mpsc::channel(16);
    drop(receiver);
    handler
        .peer_handles
        .insert(peer_id, PeerHandle::new_for_test(sender));

    let (channel_tx, _channel_rx) = oneshot::channel::<Message>();
    let result = handler.dispatch_request(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::NotFound(GetData::Block(BlockHash::all_zeros())),
        channel_tx,
        &mut MockRequestSender::new(),
    );
    assert!(result.is_ok());

    // Stale handle should have been removed on Closed
    assert!(
        !handler.peer_handles.contains_key(&peer_id),
        "Stale handle should be removed after Closed error"
    );
}

#[tokio::test]
async fn test_dispatch_request_records_inventory_knowledge() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle.expect_clone().returning(|| {
        let mut cloned = ChainStoreHandle::default();
        cloned
            .expect_carried_bch_headers()
            .returning(|_, _, _| Vec::new());
        cloned.expect_is_current().returning(|| true);
        cloned
            .expect_get_missing_blockhashes()
            .returning(|_| Vec::with_capacity(0));
        cloned
    });
    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    let peer_id = PeerId::random();
    handler.add_peer(peer_id);
    let block_hash = BlockHash::all_zeros();
    let inventory = InventoryMessage::BlockHashes(vec![block_hash]);
    let (channel_tx, _channel_rx) = oneshot::channel::<Message>();

    let result = handler.dispatch_request(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::Inventory(inventory),
        channel_tx,
        &mut MockRequestSender::new(),
    );
    assert!(result.is_ok());

    assert!(
        handler
            .peer_block_knowledge()
            .peer_knows_block(&peer_id, &block_hash)
    );
}

#[tokio::test]
async fn test_dispatch_response_records_share_block_knowledge() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());

    // The cloned handle is used by handle_response -> handle_share_block,
    // which checks for duplicates, validates header, and stores the block.
    chain_store_handle.expect_clone().returning(|| {
        let mut cloned = ChainStoreHandle::default();
        cloned
            .expect_carried_bch_headers()
            .returning(|_, _, _| Vec::new());
        cloned.expect_share_block_exists().returning(|_| false);
        cloned.expect_is_candidate().returning(|_| false);
        cloned.expect_add_share_block().returning(|_| Ok(()));
        cloned
    });

    let mut mock_validator = MockDefaultShareValidator::default();
    mock_validator
        .expect_validate_header_on_arrival()
        .returning(|_| Ok(()));
    mock_validator
        .expect_validate_block_size()
        .returning(|_| Ok(()));
    mock_validator
        .expect_validate_body_matches_header()
        .returning(|_| Ok(()));
    mock_validator
        .expect_validate_with_pool_difficulty()
        .returning(|_, _| Ok(()));

    let mut handler =
        build_test_handler_with_validator(chain_store_handle, swarm_tx, Arc::new(mock_validator));

    let peer_id = libp2p::PeerId::random();
    let block = valid_share_block_from_fixture();
    let block_hash = block.block_hash();

    let result = handler.dispatch_response(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::ShareBlock(block, Vec::new()),
    );
    assert!(result.is_ok());

    // Knowledge is recorded before handle_response processes the block
    assert!(
        handler
            .peer_block_knowledge()
            .peer_knows_block(&peer_id, &block_hash)
    );
}

#[tokio::test]
async fn test_dispatch_response_records_inventory_knowledge() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle
        .expect_clone()
        .returning(ChainStoreHandle::default);

    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    let peer_id = libp2p::PeerId::random();
    let block_hash = BlockHash::all_zeros();
    let inventory = InventoryMessage::BlockHashes(vec![block_hash]);

    let result = handler.dispatch_response(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::Inventory(inventory),
    );
    assert!(result.is_ok());

    assert!(
        handler
            .peer_block_knowledge()
            .peer_knows_block(&peer_id, &block_hash)
    );
}

/// A peer this node reaches only through its own lookup has its handshake
/// acknowledged and nothing more: no sync starts, so nothing is in flight when
/// the lookup closes, and share-chain traffic goes to it only once the peer
/// has a connection that is not a lookup.
#[tokio::test]
async fn test_a_lookup_only_peer_is_acked_and_not_synced() {
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    // No expectations: a sync would read the tip and panic.
    let mut handler = build_test_handler(ChainStoreHandle::default(), swarm_tx);
    let peer_id = PeerId::random();
    handler.add_peer(peer_id);
    handler.set_lookup_only(peer_id);
    let (response_tx, _response_rx) = oneshot::channel::<Message>();

    let handshake = Message::Handshake(crate::node::messages::HandshakeData {
        tip_height: 7,
        tip_hash: BlockHash::all_zeros(),
        message_version: None,
    });
    handler
        .dispatch_request(
            peer_id,
            ConnectionId::new_unchecked(1),
            handshake,
            response_tx,
            &mut MockRequestSender::new(),
        )
        .unwrap();

    assert!(matches!(
        swarm_rx.try_recv(),
        Ok(SwarmSend::Response(_, Message::Ack))
    ));
    tokio::task::yield_now().await;
    assert!(swarm_rx.try_recv().is_err(), "no getheaders follows");
    assert!(!handler.is_share_chain_peer(&peer_id));

    assert!(handler.clear_lookup_only(&peer_id));
    assert!(handler.is_share_chain_peer(&peer_id), "it sent a handshake");
    handler.remove_peer(&peer_id);
    assert!(!handler.is_share_chain_peer(&peer_id));
}

/// Share-chain traffic waits for the peer's handshake.
#[tokio::test]
async fn test_a_peer_is_a_share_chain_peer_once_it_sends_a_handshake() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle.expect_clone().returning(|| {
        // The peer's tip is ours, so the handshake starts no sync.
        let mut mock = ChainStoreHandle::default();
        mock.expect_get_tip_height().returning(|| Ok(Some(7)));
        mock.expect_get_chain_tip()
            .returning(|| Ok(BlockHash::all_zeros()));
        mock
    });
    let mut handler = build_test_handler(chain_store_handle, swarm_tx);
    let peer_id = PeerId::random();
    handler.add_peer(peer_id);
    assert!(!handler.is_share_chain_peer(&peer_id));

    let (response_tx, _response_rx) = oneshot::channel::<Message>();
    let handshake = Message::Handshake(crate::node::messages::HandshakeData {
        tip_height: 7,
        tip_hash: BlockHash::all_zeros(),
        message_version: None,
    });
    handler
        .dispatch_request(
            peer_id,
            ConnectionId::new_unchecked(1),
            handshake,
            response_tx,
            &mut MockRequestSender::new(),
        )
        .unwrap();

    assert!(handler.is_share_chain_peer(&peer_id));
}

/// A share-chain peer's first handshake sends the block fetcher the
/// share-chain peers, so blocks with no preferred peer are fetched round robin
/// over every share-chain peer, not only the peers whose header sync ended. A
/// repeated handshake sends nothing more.
#[tokio::test]
async fn test_a_handshake_sends_the_block_fetcher_the_share_chain_peers() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle.expect_clone().returning(|| {
        // The peer's tip is ours, so the handshake starts no sync.
        let mut mock = ChainStoreHandle::default();
        mock.expect_get_tip_height().returning(|| Ok(Some(7)));
        mock.expect_get_chain_tip()
            .returning(|| Ok(BlockHash::all_zeros()));
        mock
    });
    let mut handler = build_test_handler(chain_store_handle, swarm_tx);
    let (block_fetcher_tx, mut block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    handler.block_fetcher_handle = block_fetcher_tx;
    let peer_id = PeerId::random();
    handler.add_peer(peer_id);
    let handshake = Message::Handshake(crate::node::messages::HandshakeData {
        tip_height: 7,
        tip_hash: BlockHash::all_zeros(),
        message_version: None,
    });

    let (response_tx, _response_rx) = oneshot::channel::<Message>();
    handler
        .dispatch_request(
            peer_id,
            ConnectionId::new_unchecked(1),
            handshake.clone(),
            response_tx,
            &mut MockRequestSender::new(),
        )
        .unwrap();

    match block_fetcher_rx.try_recv() {
        Ok(BlockFetcherEvent::PeersUpdated(peers)) => assert_eq!(peers, vec![peer_id]),
        Ok(other) => panic!("Expected PeersUpdated, got: {other}"),
        Err(error) => panic!("Expected PeersUpdated, got: {error}"),
    }

    let (response_tx, _response_rx) = oneshot::channel::<Message>();
    handler
        .dispatch_request(
            peer_id,
            ConnectionId::new_unchecked(1),
            handshake,
            response_tx,
            &mut MockRequestSender::new(),
        )
        .unwrap();
    assert!(block_fetcher_rx.try_recv().is_err());
}

/// A lookup-only peer's handshake does not reach the block fetcher; the peer
/// does once it has a connection that is not a lookup.
#[tokio::test]
async fn test_a_lookup_only_peer_reaches_the_block_fetcher_once_it_is_a_share_chain_peer() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    // No expectations: a sync would read the tip and panic.
    let mut handler = build_test_handler(ChainStoreHandle::default(), swarm_tx);
    let (block_fetcher_tx, mut block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    handler.block_fetcher_handle = block_fetcher_tx;
    let peer_id = PeerId::random();
    handler.add_peer(peer_id);
    handler.set_lookup_only(peer_id);
    let (response_tx, _response_rx) = oneshot::channel::<Message>();
    handler
        .dispatch_request(
            peer_id,
            ConnectionId::new_unchecked(1),
            Message::Handshake(crate::node::messages::HandshakeData {
                tip_height: 7,
                tip_hash: BlockHash::all_zeros(),
                message_version: None,
            }),
            response_tx,
            &mut MockRequestSender::new(),
        )
        .unwrap();
    assert!(
        block_fetcher_rx.try_recv().is_err(),
        "a lookup-only peer is not a share-chain peer"
    );

    assert!(handler.clear_lookup_only(&peer_id));

    match block_fetcher_rx.try_recv() {
        Ok(BlockFetcherEvent::PeersUpdated(peers)) => assert_eq!(peers, vec![peer_id]),
        Ok(other) => panic!("Expected PeersUpdated, got: {other}"),
        Err(error) => panic!("Expected PeersUpdated, got: {error}"),
    }
}

/// The share-chain peers sent to the block fetcher leave out a peer that
/// sent a handshake but is connected only through this node's lookup.
#[tokio::test]
async fn test_the_block_fetcher_peers_leave_out_a_lookup_only_peer() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle.expect_clone().returning(|| {
        // The peer's tip is ours, so the handshake starts no sync.
        let mut mock = ChainStoreHandle::default();
        mock.expect_get_tip_height().returning(|| Ok(Some(7)));
        mock.expect_get_chain_tip()
            .returning(|| Ok(BlockHash::all_zeros()));
        mock
    });
    let mut handler = build_test_handler(chain_store_handle, swarm_tx);
    let (block_fetcher_tx, mut block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    handler.block_fetcher_handle = block_fetcher_tx;
    let lookup_peer = PeerId::random();
    let share_chain_peer = PeerId::random();
    handler.add_peer(lookup_peer);
    handler.add_peer(share_chain_peer);
    handler.set_lookup_only(lookup_peer);
    let handshake = Message::Handshake(crate::node::messages::HandshakeData {
        tip_height: 7,
        tip_hash: BlockHash::all_zeros(),
        message_version: None,
    });
    let (response_tx, _response_rx) = oneshot::channel::<Message>();
    handler
        .dispatch_request(
            lookup_peer,
            ConnectionId::new_unchecked(1),
            handshake.clone(),
            response_tx,
            &mut MockRequestSender::new(),
        )
        .unwrap();

    let (response_tx, _response_rx) = oneshot::channel::<Message>();
    handler
        .dispatch_request(
            share_chain_peer,
            ConnectionId::new_unchecked(2),
            handshake,
            response_tx,
            &mut MockRequestSender::new(),
        )
        .unwrap();

    match block_fetcher_rx.try_recv() {
        Ok(BlockFetcherEvent::PeersUpdated(peers)) => assert_eq!(peers, vec![share_chain_peer]),
        Ok(other) => panic!("Expected PeersUpdated, got: {other}"),
        Err(error) => panic!("Expected PeersUpdated, got: {error}"),
    }
}

/// A peer whose lookup clears before it sent a handshake is not yet a
/// share-chain peer, and a peer that was never lookup only has nothing to
/// clear: neither reaches the block fetcher.
#[tokio::test]
async fn test_clearing_a_lookup_without_a_handshake_does_not_reach_the_block_fetcher() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut handler = build_test_handler(ChainStoreHandle::default(), swarm_tx);
    let (block_fetcher_tx, mut block_fetcher_rx) = block_fetcher::create_block_fetcher_channel();
    handler.block_fetcher_handle = block_fetcher_tx;
    let lookup_peer = PeerId::random();
    handler.add_peer(lookup_peer);
    handler.set_lookup_only(lookup_peer);

    assert!(handler.clear_lookup_only(&lookup_peer));
    assert!(block_fetcher_rx.try_recv().is_err(), "it sent no handshake");

    assert!(!handler.clear_lookup_only(&PeerId::random()));
    assert!(
        block_fetcher_rx.try_recv().is_err(),
        "it was never a lookup"
    );
}

#[tokio::test]
async fn test_remove_peer() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle
        .expect_carried_bch_headers()
        .returning(|_, _, _| Vec::new());
    chain_store_handle.expect_clone().returning(|| {
        let mut cloned = ChainStoreHandle::default();
        cloned
            .expect_carried_bch_headers()
            .returning(|_, _, _| Vec::new());
        cloned.expect_is_current().returning(|| true);
        cloned
            .expect_get_missing_blockhashes()
            .returning(|_| Vec::with_capacity(0));
        cloned
    });
    let mut handler = build_test_handler(chain_store_handle, swarm_tx);

    let peer_id = PeerId::random();
    handler.add_peer(peer_id);
    let block_hash = BlockHash::all_zeros();
    let inventory = InventoryMessage::BlockHashes(vec![block_hash]);
    let (channel_tx, _channel_rx) = oneshot::channel::<Message>();

    let _ = handler.dispatch_request(
        peer_id,
        ConnectionId::new_unchecked(1),
        Message::Inventory(inventory),
        channel_tx,
        &mut MockRequestSender::new(),
    );
    assert!(
        handler
            .peer_block_knowledge()
            .peer_knows_block(&peer_id, &block_hash)
    );
    assert!(handler.peer_handles.contains_key(&peer_id));

    handler.remove_peer(&peer_id);
    assert!(
        !handler
            .peer_block_knowledge()
            .peer_knows_block(&peer_id, &block_hash)
    );
    assert!(!handler.peer_handles.contains_key(&peer_id));
}

/// The set of services holds one for each peer, not one for every peer that
/// ever connected.
#[tokio::test]
async fn services_of_peers_that_left_are_forgotten() {
    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let mut handler = build_test_handler(ChainStoreHandle::default(), swarm_tx);
    for _ in 0..3 {
        let peer_id = PeerId::random();
        handler.add_peer(peer_id);
        handler.remove_peer(&peer_id);
        // The service sees its closed channel and ends
        tokio::task::yield_now().await;
    }

    handler.add_peer(PeerId::random());

    assert_eq!(handler.peer_services.len(), 1);
}

/// A stop waits for a service that is just answering its peer: it comes to its
/// end while the workers and channels it sends to are still there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_waits_for_the_services_of_the_peers() {
    let (swarm_tx, mut swarm_rx) = mpsc::channel(32);
    let (reading_tx, reading_rx) = oneshot::channel();
    let (go_on_tx, go_on_rx) = std::sync::mpsc::channel::<()>();
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle.expect_clone().return_once(move || {
        let mut chain_store_handle = ChainStoreHandle::default();
        // The service reads the store without a pause while the stop comes
        chain_store_handle.expect_get_share().return_once(move |_| {
            reading_tx.send(()).unwrap();
            go_on_rx.recv().unwrap();
            None
        });
        chain_store_handle
    });
    let mut handler = build_test_handler(chain_store_handle, swarm_tx);
    let peer_id = PeerId::random();
    handler.add_peer(peer_id);
    let (channel_tx, _channel_rx) = oneshot::channel::<Message>();
    handler
        .dispatch_request(
            peer_id,
            ConnectionId::new_unchecked(1),
            Message::GetData(GetData::Block(BlockHash::all_zeros())),
            channel_tx,
            &mut MockRequestSender::new(),
        )
        .unwrap();
    reading_rx.await.unwrap();

    tokio::join!(handler.stop_peer_services(), async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        go_on_tx.send(()).unwrap();
    });

    assert!(matches!(
        swarm_rx.try_recv(),
        Ok(SwarmSend::Response(_, Message::NotFound(_)))
    ));
    assert!(handler.peer_services.is_empty());
}

/// A handler of a node whose own chain is where every peer's is, so a
/// handshake starts no sync, with its out-of-band notes.
fn build_test_handler_with_notes() -> (
    RequestResponseHandler<TestChannel>,
    crate::out_of_band::notes::NotesTask,
    mpsc::Receiver<SwarmSend<TestChannel>>,
) {
    let (swarm_tx, swarm_rx) = mpsc::channel(32);
    let mut chain_store_handle = ChainStoreHandle::default();
    chain_store_handle.expect_clone().returning(|| {
        let mut mock = ChainStoreHandle::default();
        mock.expect_get_tip_height().returning(|| Ok(Some(7)));
        mock.expect_get_chain_tip()
            .returning(|| Ok(BlockHash::all_zeros()));
        mock
    });
    let mut handler = build_test_handler(chain_store_handle, swarm_tx);
    let (network, _news, _commands) = crate::out_of_band::test_support::notes_network(None);
    handler.notes = Some(network.handle);
    (handler, network.task, swarm_rx)
}

fn send_handshake(
    handler: &mut RequestResponseHandler<TestChannel>,
    peer_id: PeerId,
    message_version: Option<u32>,
) {
    let (response_tx, _response_rx) = oneshot::channel::<Message>();
    handler
        .dispatch_request(
            peer_id,
            ConnectionId::new_unchecked(1),
            Message::Handshake(crate::node::messages::HandshakeData {
                tip_height: 7,
                tip_hash: BlockHash::all_zeros(),
                message_version,
            }),
            response_tx,
            &mut MockRequestSender::new(),
        )
        .unwrap();
}

/// The notes task hears of a peer once, and only of one whose handshake
/// gave a message version with out-of-band messages: an older node drops a
/// connection that sends it a message it cannot read.
#[tokio::test]
async fn test_notes_are_traded_only_with_peers_that_read_them() {
    let (mut handler, mut task, _swarm_rx) = build_test_handler_with_notes();
    let last_without = OUT_OF_BAND_MESSAGE_VERSION - 1;
    for (message_version, takes_notes) in [
        (None, false),
        (Some(last_without), false),
        (Some(OUT_OF_BAND_MESSAGE_VERSION), true),
        (Some(OUT_OF_BAND_MESSAGE_VERSION + 1), true),
    ] {
        let peer_id = PeerId::random();
        handler.add_peer(peer_id);
        send_handshake(&mut handler, peer_id, message_version);
        send_handshake(&mut handler, peer_id, message_version);
        handler.remove_peer(&peer_id);
        let expected = if takes_notes {
            vec![(peer_id, true), (peer_id, false)]
        } else {
            Vec::new()
        };
        assert_eq!(task.peer_changes(), expected, "{message_version:?}");
    }
}

/// A peer that asks for notes before its handshake, or on an older message
/// version, is answered as if this node had no such service: an older peer
/// would take the signatures for bad ones.
#[tokio::test]
async fn test_notes_are_served_only_to_peers_that_read_them() {
    let (mut handler, _task, _swarm_rx) = build_test_handler_with_notes();
    let older = PeerId::random();
    let same = PeerId::random();
    let newer = PeerId::random();
    handler.add_peer(older);
    handler.add_peer(same);
    handler.add_peer(newer);
    assert!(handler.notes_for(&older).is_none());
    assert!(handler.notes_for(&same).is_none());

    let version = OUT_OF_BAND_MESSAGE_VERSION;
    send_handshake(&mut handler, older, Some(version - 1));
    send_handshake(&mut handler, same, Some(version));
    send_handshake(&mut handler, newer, Some(version + 1));

    assert!(handler.notes_for(&older).is_none());
    assert!(handler.notes_for(&same).is_some());
    assert!(handler.notes_for(&newer).is_some());
}

/// A peer reached only by a lookup trades no notes until it has a
/// connection that is not one.
#[tokio::test]
async fn test_a_lookup_only_peer_trades_no_notes() {
    let (mut handler, mut task, _swarm_rx) = build_test_handler_with_notes();
    let peer_id = PeerId::random();
    handler.add_peer(peer_id);
    handler.set_lookup_only(peer_id);
    send_handshake(&mut handler, peer_id, Some(OUT_OF_BAND_MESSAGE_VERSION));
    assert_eq!(task.peer_changes(), Vec::new());
    assert!(handler.clear_lookup_only(&peer_id));
    assert_eq!(task.peer_changes(), vec![(peer_id, true)]);
    // Cleared again, it is the same peer.
    assert!(!handler.clear_lookup_only(&peer_id));
    assert_eq!(task.peer_changes(), Vec::new());
}

/// An out-of-band answer goes to the task that asked for it. A node without
/// the service drops it. Neither gives it to the response worker.
#[tokio::test]
async fn test_out_of_band_answers_go_to_the_notes_task() {
    use crate::node::messages::out_of_band::OutOfBandMessage;

    let (swarm_tx, _swarm_rx) = mpsc::channel(32);
    let (mut handler, mut response_worker_rx) = build_test_handler_parts(
        ChainStoreHandle::default(),
        swarm_tx,
        Arc::new(MockDefaultShareValidator::default()),
    );
    let (network, _news, _commands) = crate::out_of_band::test_support::notes_network(None);
    let mut task = network.task;
    let peer_id = PeerId::random();
    let answer = OutOfBandMessage::NotFound(bitcoin::Txid::from_byte_array([7; 32]));
    let mut dispatch = |handler: &mut RequestResponseHandler<TestChannel>| {
        handler
            .dispatch_response(
                peer_id,
                ConnectionId::new_unchecked(1),
                Message::OutOfBand(answer.clone()),
            )
            .unwrap();
        assert!(response_worker_rx.try_recv().is_err());
    };
    dispatch(&mut handler);
    assert_eq!(task.answers(), Vec::new());
    handler.notes = Some(network.handle);
    dispatch(&mut handler);
    assert_eq!(task.answers(), vec![(peer_id, answer.clone())]);
}
