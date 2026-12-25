// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::node::p2p_message_handlers::receivers::block_receiver::{
    BlockReceiverEvent, BlockReceiverHandle, ReceiveOutcome,
};
use crate::node::request_response_handler::block_fetcher::{BlockFetcherEvent, BlockFetcherHandle};
use crate::node::validation_worker::{ValidationEvent, ValidationSender};
#[cfg(test)]
#[mockall_double::double]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(not(test))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::shares::share_block::ShareBlock;
use crate::shares::validation::{
    FailureKind, ShareValidator, ValidationError, validate_coinbase_only_at_index_zero,
};
use bitcoin::BlockHash;
use libp2p::PeerId;
use std::error::Error;
use tokio::sync::oneshot;
use tracing::{debug, error, warn};

/// Handle a ShareBlock received from a peer.
///
/// Called both when a peer broadcasts a new share directly (inbound request)
/// and when we receive a share in response to a GetData request (response).
///
/// Duplicates already in the store are handled directly: confirmed blocks
/// are skipped, unconfirmed blocks are re-sent to validation. New blocks
/// pass a minimal PoW check (DoS gate) then are forwarded to the
/// BlockReceiver actor which buffers them until their dependency DAG is
/// complete, validates ASERT difficulty, stores them, and sends them to
/// the validation worker.
///
/// An error makes a pushing peer's service disconnect it. A share refused
/// only because its time is ahead of the local clock is dropped with `Ok`
/// instead, keeping its sender (`drop_share_ahead_of_clock`).
///
/// `peer_id` is the peer that sent the block. The block fetcher's request
/// for this hash is cleared for a stored block or one that passed the
/// arrival gates, whoever sent it. A copy that is not taken -- rejected at
/// a gate, dated ahead of the local clock, or with its weak shares pruned
/// where whole ones are needed -- moves the request on to another peer, and
/// only when `peer_id` is the peer it was requested from, so a peer sending
/// a bad copy cannot cancel the fetch of a block it was not asked for.
pub async fn handle_share_block(
    share_block: ShareBlock,
    peer_id: PeerId,
    chain_store_handle: &ChainStoreHandle,
    validation_tx: ValidationSender,
    block_receiver_handle: &BlockReceiverHandle,
    block_fetcher_handle: &BlockFetcherHandle,
    share_validator: &(dyn ShareValidator + Send + Sync),
) -> Result<(), Box<dyn Error + Send + Sync>> {
    debug!("Received ShareBlock: {:?}", share_block);

    let block_hash = share_block.block_hash();

    // Clear the fetcher's request only for a stored block or one that
    // passes the arrival gates. A bad copy must not cancel the fetch of
    // the real block; an open request is retried after its timeout, and
    // one whose own peer sent the bad copy is asked of another peer.

    // Block already stored: skip the add but re-trigger validation if
    // the block has not been confirmed yet. This handles the case where
    // the process restarted after storing a block but before validation
    // completed.
    if chain_store_handle.share_block_exists(&block_hash) {
        clear_block_fetch(block_fetcher_handle, block_hash).await;
        if !chain_store_handle.is_block_confirmed(&block_hash) {
            debug!("Share block {block_hash} in store but not confirmed, re-sending to validation");
            if let Err(send_error) = validation_tx
                .send(ValidationEvent::ValidateBlockHash(block_hash))
                .await
            {
                error!("Failed to re-send block to validation worker: {send_error}");
            }
        } else {
            debug!("Share block {block_hash} already confirmed, skipping");
        }
        return Ok(());
    }

    let gates = validate_arrival_gates(&share_block, &block_hash, share_validator);
    if !matches!(gates, Ok(ArrivalOutcome::Passed)) {
        //* Only the peer the request is in flight to can clear it
        report_block_not_delivered(block_fetcher_handle, block_hash, peer_id).await;
        return gates.map(|_| ());
    }

    //* A copy with its weak shares pruned is taken only below the payout
    //* depth, which the BlockReceiver decides: its fetch is settled after
    let weak_shares_pruned = share_block.pruned_weak_shares.is_some();
    if !weak_shares_pruned {
        clear_block_fetch(block_fetcher_handle, block_hash).await;
    }

    // Send to BlockReceiver actor for dependency buffering, ASERT
    // validation, storage, and forwarding to the validation worker.
    let (result_tx, result_rx) = oneshot::channel();
    if let Err(send_error) = block_receiver_handle
        .send(BlockReceiverEvent::ShareBlockReceived {
            share_block,
            result_tx,
        })
        .await
    {
        error!("Failed to send block to BlockReceiver: {send_error}");
        return Err(format!("BlockReceiver channel closed: {send_error}").into());
    }

    let outcome = match result_rx.await {
        Ok(result) => result?,
        Err(recv_error) => {
            error!("BlockReceiver dropped result channel: {recv_error}");
            return Err(format!("BlockReceiver dropped result: {recv_error}").into());
        }
    };
    match outcome {
        ReceiveOutcome::WeakSharesPruned => {
            report_block_not_delivered(block_fetcher_handle, block_hash, peer_id).await;
        }
        ReceiveOutcome::Settled if weak_shares_pruned => {
            clear_block_fetch(block_fetcher_handle, block_hash).await;
        }
        ReceiveOutcome::Settled => {}
    }
    Ok(())
}

/// What the arrival gates decided about a share block they did not reject.
enum ArrivalOutcome {
    /// Every gate passed: the block goes on to the BlockReceiver.
    Passed,
    /// Dropped only for its time (`drop_share_ahead_of_clock`).
    AheadOfClock,
}

/// Run the arrival gates on a share block not yet in the store.
///
/// The gates read only the block itself, so they run before the block is
/// buffered or stored: the minimal PoW check, the coinbase proof, the size
/// bound, the body-to-header binding, and the coinbase position. Returns
/// the first failure as the error to send back to the caller.
fn validate_arrival_gates(
    share_block: &ShareBlock,
    block_hash: &BlockHash,
    share_validator: &(dyn ShareValidator + Send + Sync),
) -> Result<ArrivalOutcome, Box<dyn Error + Send + Sync>> {
    // If new block not in store, run minimal PoW check for dos prevention
    if let Err(validation_error) = share_validator.validate_header_on_arrival(&share_block.header) {
        if validation_error.kind() == FailureKind::Recoverable {
            return drop_share_ahead_of_clock(share_block, share_validator, validation_error)
                .map(|()| ArrivalOutcome::AheadOfClock);
        }
        warn!("Rejecting share block {block_hash} with invalid header: {validation_error}");
        return Err(format!("Invalid share header: {validation_error}").into());
    }

    // Bind the header to its proof of work before buffering: a bitcoin
    // header replayed under other share fields fails here, so it can never
    // fill the pending buffer. The block carries its own coinbase branch.
    if let Err(validation_error) = share_validator
        .validate_coinbase_proof(&share_block.header, &share_block.template_merkle_branches)
    {
        warn!("Rejecting share block {block_hash} with invalid coinbase proof: {validation_error}");
        return Err(format!("Invalid coinbase proof: {validation_error}").into());
    }

    // Bound the block's size before the BlockReceiver buffers it.
    if let Err(validation_error) = share_validator.validate_block_size(share_block) {
        warn!("Rejecting oversized share block {block_hash}: {validation_error}");
        return Err(format!("Oversized share block: {validation_error}").into());
    }

    // Tie the transactions to the hash the block is buffered and stored under.
    // The block's identity is its header hash, so without this a peer can
    // attach unrelated transactions -- including to a block we asked for by
    // hash -- and have them buffered and stored. Runs after the size check so
    // the work is bounded, and reads nothing but the block itself. A failure
    // is a bad copy of the block, never stored, so the hash stays fetchable.
    if let Err(validation_error) = share_validator.validate_body_matches_header(share_block) {
        warn!(
            "Rejecting share block {block_hash} whose body does not match its header: {validation_error}"
        );
        return Err(
            format!("Share block body does not match its header: {validation_error}").into(),
        );
    }

    // A coinbase-shaped transaction after index 0 makes the block itself
    // invalid, since the header commits to it. Reject it here: the store
    // refuses such transactions, so rejecting here avoids a BlockReceiver
    // write failure and drops a bad batch cleanly.
    if let Err(validation_error) = validate_coinbase_only_at_index_zero(share_block) {
        warn!(
            "Rejecting share block {block_hash} with a coinbase after index 0: {validation_error}"
        );
        return Err(format!("Share block has a coinbase after index 0: {validation_error}").into());
    }

    Ok(ArrivalOutcome::Passed)
}

/// Tell the block fetcher it no longer needs to fetch `block_hash`.
///
/// Call only once the block is stored or has passed the arrival gates:
/// then the block is the real one, whoever sent it. A copy that fails a gate
/// is reported as `BlockNotDelivered` instead, which only the asked peer can
/// use to clear the request.
async fn clear_block_fetch(block_fetcher_handle: &BlockFetcherHandle, block_hash: BlockHash) {
    let _ = block_fetcher_handle
        .send(BlockFetcherEvent::BlockRequestCompleted(block_hash))
        .await;
}

/// Tell the block fetcher that `peer_id` has no body for `block_hash`, or
/// sent a copy that was not taken. The fetcher asks another peer if the
/// request was in flight to `peer_id`, and ignores this otherwise.
pub(crate) async fn report_block_not_delivered(
    block_fetcher_handle: &BlockFetcherHandle,
    block_hash: BlockHash,
    peer_id: PeerId,
) {
    let _ = block_fetcher_handle
        .send(BlockFetcherEvent::BlockNotDelivered {
            blockhash: block_hash,
            peer_id,
        })
        .await;
}

/// Drop a share refused on arrival only because its time is ahead of the
/// local clock (`validate_header_on_arrival`'s one `Recoverable` rule),
/// keeping its sender.
///
/// An honest peer whose clock runs fast relays such shares, so the share is
/// dropped without disconnecting the sender: it is not buffered, stored or
/// relayed, and is accepted when offered again once its time has come. The
/// sender is kept only when the share passes every other header rule and
/// its coinbase proof binds the header to its proof of work, so a time ahead
/// never spares a share without proof of work the disconnect any other bad
/// share gets. The body checks are skipped: a dropped body is never buffered
/// or stored, and a share relayed by hash arrives here without its weak
/// shares or payouts.
fn drop_share_ahead_of_clock(
    share_block: &ShareBlock,
    share_validator: &(dyn ShareValidator + Send + Sync),
    clock_error: ValidationError,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let block_hash = share_block.block_hash();
    if let Err(validation_error) =
        share_validator.validate_header_on_arrival_ignoring_clock(&share_block.header)
    {
        warn!("Rejecting share block {block_hash} with invalid header: {validation_error}");
        return Err(format!("Invalid share header: {validation_error}").into());
    }
    if let Err(validation_error) = share_validator
        .validate_coinbase_proof(&share_block.header, &share_block.template_merkle_branches)
    {
        warn!("Rejecting share block {block_hash} with invalid coinbase proof: {validation_error}");
        return Err(format!("Invalid coinbase proof: {validation_error}").into());
    }
    warn!(
        "Dropping share block {block_hash} dated ahead of the local clock, sender kept (check this node's clock): {clock_error}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Chain;
    use crate::node::p2p_message_handlers::receivers::block_receiver::create_block_receiver_channel;
    use crate::node::request_response_handler::block_fetcher::{
        BlockFetcherReceiver, create_block_fetcher_channel,
    };
    use crate::node::validation_worker;
    use crate::node::validation_worker::ValidationReceiver;
    use crate::pool_difficulty::MockPoolDifficulty;
    use crate::shares::share_block::ShareHeader;
    use crate::shares::validation::{
        DefaultShareValidator, MAX_FUTURE_TIME_SECS, MockDefaultShareValidator, ValidationError,
    };
    use crate::shares::weak::{PrunedWeakShares, WeakShare};
    use crate::test_utils::{
        TestShareBlockBuilder, empty_share_block_from_header, load_share_headers_test_data,
        test_coinbase_transaction, test_weak_share_on,
    };
    use crate::utils::time_provider::{TestTimeProvider, TimeProvider};
    use bitcoin::hashes::Hash;
    use bitcoin::{Address, CompactTarget, Network, PubkeyHash, ScriptBuf, TxMerkleNode};
    use mockall::predicate::*;
    use p2poolv2_wallet::payout_address::PayoutAddress;
    use p2poolv2_wallet::share_owner::ShareOwner;
    use std::sync::Arc;
    use std::time::SystemTime;

    /// Create test validation, block receiver, and block fetcher handles.
    fn test_handles() -> (
        ValidationSender,
        ValidationReceiver,
        BlockReceiverHandle,
        BlockFetcherHandle,
        BlockFetcherReceiver,
    ) {
        let (validation_tx, validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, _block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, block_fetcher_rx) = create_block_fetcher_channel();
        (
            validation_tx,
            validation_rx,
            block_receiver_handle,
            block_fetcher_handle,
            block_fetcher_rx,
        )
    }

    #[tokio::test]
    async fn test_handle_share_block_success() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["valid_header"].clone()).unwrap();
        let share_block = empty_share_block_from_header(header);
        let block_hash = share_block.block_hash();

        // Block not yet in store
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);

        let mut mock_validator = MockDefaultShareValidator::default();
        mock_validator
            .expect_validate_header_on_arrival()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_coinbase_proof()
            .returning(|_, _| Ok(()));
        mock_validator
            .expect_validate_block_size()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_body_matches_header()
            .returning(|_| Ok(()));

        let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        // Spawn a task to respond Ok on the oneshot
        tokio::spawn(async move {
            if let Some(BlockReceiverEvent::ShareBlockReceived { result_tx, .. }) =
                block_receiver_rx.recv().await
            {
                let _ = result_tx.send(Ok(ReceiveOutcome::Settled));
            }
        });

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;
        assert!(result.is_ok());

        let fetcher_event = block_fetcher_rx
            .try_recv()
            .expect("Expected BlockRequestCompleted event for new block");
        match fetcher_event {
            BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, block_hash),
            other => panic!("Expected BlockRequestCompleted, got: {other}"),
        }
    }

    /// A block whose header commits to a coinbase-shaped transaction after
    /// index 0 is rejected before it is buffered or stored.
    #[tokio::test]
    async fn test_handle_share_block_coinbase_after_index_zero_rejected_before_buffering() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let share_block = TestShareBlockBuilder::new()
            .prev_share_blockhash(
                "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5".to_string(),
            )
            .add_transaction(test_coinbase_transaction(1))
            .build();
        let block_hash = share_block.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);

        let mut mock_validator = MockDefaultShareValidator::default();
        mock_validator
            .expect_validate_header_on_arrival()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_coinbase_proof()
            .returning(|_, _| Ok(()));
        mock_validator
            .expect_validate_block_size()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_body_matches_header()
            .returning(|_| Ok(()));

        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;

        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("only index 0"),
            "expected a coinbase position rejection"
        );
        assert!(
            block_receiver_rx.try_recv().is_err(),
            "a block with a coinbase after index 0 must never be buffered or stored"
        );
        assert!(
            validation_rx.try_recv().is_err(),
            "a block rejected on arrival must not be queued for validation"
        );
        match block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a rejected block")
        {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(sender, peer_id);
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    #[tokio::test]
    async fn test_handle_share_block_confirmed_duplicate_skips() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["valid_header"].clone()).unwrap();
        let share_block = empty_share_block_from_header(header);
        let block_hash = share_block.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| true);
        chain_store_handle
            .expect_is_block_confirmed()
            .with(eq(block_hash))
            .returning(|_| true);

        let mock_validator = MockDefaultShareValidator::default();

        let (
            validation_tx,
            mut validation_rx,
            block_receiver_handle,
            block_fetcher_handle,
            _block_fetcher_rx,
        ) = test_handles();
        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;
        assert!(result.is_ok());

        assert!(
            validation_rx.try_recv().is_err(),
            "No validation event expected for confirmed duplicate block"
        );
    }

    #[tokio::test]
    async fn test_handle_share_block_unconfirmed_duplicate_triggers_validation() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["valid_header"].clone()).unwrap();
        let share_block = empty_share_block_from_header(header);
        let block_hash = share_block.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| true);
        chain_store_handle
            .expect_is_block_confirmed()
            .with(eq(block_hash))
            .returning(|_| false);

        let mock_validator = MockDefaultShareValidator::default();

        let (
            validation_tx,
            mut validation_rx,
            block_receiver_handle,
            block_fetcher_handle,
            mut block_fetcher_rx,
        ) = test_handles();
        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;
        assert!(result.is_ok());

        let event = validation_rx
            .try_recv()
            .expect("Expected validation event for unconfirmed stored block");
        match event {
            ValidationEvent::ValidateBlockHash(hash) => assert_eq!(hash, block_hash),
            ValidationEvent::ValidateShareBlock(_) => {
                panic!("Expected ValidateBlockHash, got ValidateShareBlock")
            }
        }

        //* A stored block needs no fetch, so its request is cleared
        let fetcher_event = block_fetcher_rx
            .try_recv()
            .expect("Expected BlockRequestCompleted event for unconfirmed duplicate");
        match fetcher_event {
            BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, block_hash),
            other => panic!("Expected BlockRequestCompleted, got: {other}"),
        }
    }

    #[tokio::test]
    async fn test_handle_share_block_invalid_header_rejected() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["tight_target_header"].clone()).unwrap();
        let share_block = empty_share_block_from_header(header);
        let block_hash = share_block.block_hash();

        // Block not yet in store
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);

        let mut mock_validator = MockDefaultShareValidator::default();
        mock_validator
            .expect_validate_header_on_arrival()
            .returning(|_| {
                Err(ValidationError::consensus(
                    "Insufficient work: block hash does not meet share target",
                ))
            });

        let (
            validation_tx,
            mut validation_rx,
            block_receiver_handle,
            block_fetcher_handle,
            mut block_fetcher_rx,
        ) = test_handles();
        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid share header"),
            "Expected invalid share header error"
        );

        // No validation event should be sent for invalid header
        assert!(
            validation_rx.try_recv().is_err(),
            "No validation event expected for invalid header"
        );

        //* The sender is reported, so only the peer the block was requested
        //* from can clear its fetch
        let fetcher_event = block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a block failing the arrival header check");
        match fetcher_event {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(
                    sender, peer_id,
                    "the event must name the peer that sent the block"
                );
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    /// An oversized block is rejected at the DoS gate, before the BlockReceiver
    /// can buffer it. Until this check the only size bound is the transport's
    /// A block whose transactions do not match its header's merkle root is
    /// rejected before it reaches the BlockReceiver.
    ///
    /// A block's identity is its header hash, so without this check a peer can
    /// attach arbitrary transactions -- including in reply to a block we asked
    /// for by hash -- and have them buffered and stored under a hash that says
    /// nothing about them. The header binds the transactions through its
    /// proof's witness root, and checking it needs nothing but the block itself.
    #[tokio::test]
    async fn test_handle_share_block_body_not_matching_header_rejected_before_buffering() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["valid_header"].clone()).unwrap();
        let share_block = empty_share_block_from_header(header);
        let block_hash = share_block.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);

        let mut mock_validator = MockDefaultShareValidator::default();
        mock_validator
            .expect_validate_header_on_arrival()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_coinbase_proof()
            .returning(|_, _| Ok(()));
        mock_validator
            .expect_validate_block_size()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_body_matches_header()
            .returning(|_| {
                Err(ValidationError::consensus(
                    "Share transactions witness root a does not match the header's b",
                ))
            });

        let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("does not match its header"),
            "expected a body mismatch rejection"
        );
        assert!(
            block_receiver_rx.try_recv().is_err(),
            "a block whose transactions are not the ones its hash commits to must not be buffered"
        );
        let fetcher_event = block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a block whose body does not match its header");
        match fetcher_event {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(
                    sender, peer_id,
                    "the event must name the peer that sent the block"
                );
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    /// A block whose coinbase proof fails is rejected before it is buffered.
    /// The proof is what binds the share fields to the bitcoin header's proof
    /// of work; without this gate one bitcoin header replays under unlimited
    /// parents, each taking a pending slot it never releases.
    #[tokio::test]
    async fn test_handle_share_block_invalid_coinbase_proof_rejected_before_buffering() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["valid_header"].clone()).unwrap();
        let share_block = empty_share_block_from_header(header);
        let block_hash = share_block.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);

        let mut mock_validator = MockDefaultShareValidator::default();
        mock_validator
            .expect_validate_header_on_arrival()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_coinbase_proof()
            .returning(|_, _| {
                Err(ValidationError::consensus(
                    "Invalid coinbase proof: proof gives merkle root a, bitcoin header has b",
                ))
            });

        let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;

        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("coinbase proof"),
            "expected a coinbase proof rejection"
        );
        assert!(
            block_receiver_rx.try_recv().is_err(),
            "a block not bound to its proof of work must not be buffered"
        );
        let fetcher_event = block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a block failing its coinbase proof");
        match fetcher_event {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(
                    sender, peer_id,
                    "the event must name the peer that sent the block"
                );
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    /// An oversized block is rejected before it is buffered. Without that check
    /// the only bound on a received block is the transport's
    /// `MAX_P2P_MESSAGE_SIZE`, so a single minimum-difficulty share could
    /// otherwise pin up to a megabyte in the pending set.
    #[tokio::test]
    async fn test_handle_share_block_oversized_rejected_before_buffering() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["valid_header"].clone()).unwrap();
        let share_block = empty_share_block_from_header(header);
        let block_hash = share_block.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);

        let mut mock_validator = MockDefaultShareValidator::default();
        mock_validator
            .expect_validate_header_on_arrival()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_coinbase_proof()
            .returning(|_, _| Ok(()));
        mock_validator.expect_validate_block_size().returning(|_| {
            Err(ValidationError::consensus(
                "Block transactions size 5000000 exceeds limit of 204800",
            ))
        });

        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;

        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("Oversized"),
            "Expected oversized share block error"
        );

        assert!(
            block_receiver_rx.try_recv().is_err(),
            "An oversized block must never reach the BlockReceiver"
        );
        assert!(
            validation_rx.try_recv().is_err(),
            "No validation event expected for an oversized block"
        );

        // The fetch stays open, so a bad copy cannot cancel the real
        // block's download.
        let fetcher_event = block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for an oversized block");
        match fetcher_event {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(
                    sender, peer_id,
                    "the event must name the peer that sent the block"
                );
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    #[tokio::test]
    async fn test_handle_share_block_confirmed_duplicate_notifies_block_fetcher() {
        let mut chain_store_handle = ChainStoreHandle::default();
        let test_data = load_share_headers_test_data();
        let header: ShareHeader =
            serde_json::from_value(test_data["valid_header"].clone()).unwrap();
        let share_block = empty_share_block_from_header(header);
        let block_hash = share_block.block_hash();

        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| true);
        chain_store_handle
            .expect_is_block_confirmed()
            .with(eq(block_hash))
            .returning(|_| true);

        let mock_validator = MockDefaultShareValidator::default();

        let (
            validation_tx,
            _validation_rx,
            block_receiver_handle,
            block_fetcher_handle,
            mut block_fetcher_rx,
        ) = test_handles();
        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;
        assert!(result.is_ok());

        let fetcher_event = block_fetcher_rx
            .try_recv()
            .expect("Expected BlockRequestCompleted event for confirmed duplicate");
        match fetcher_event {
            BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, block_hash),
            other => panic!("Expected BlockRequestCompleted, got: {other}"),
        }
    }

    //* Copies of an honest Bitcoin Cash share with one carried weak share
    //* altered in a field its proof-of-work hash leaves out. The real
    //* validator refuses each at the gate, before the block receiver can
    //* buffer or store it: the share is never validated, so never marked
    //* Invalid, and the block fetcher is told who sent the bad copy, so it
    //* asks another peer if the block was asked of that one.

    /// One carried weak share's coinbase value one satoshi higher.
    #[tokio::test]
    async fn a_copy_with_a_weak_shares_coinbase_value_altered_is_a_bad_copy() {
        let mut share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .weak_shares(vec![
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(1)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(2)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
            ])
            .build();
        let block_hash = share_block.block_hash();
        share_block.weak_shares[1].coinbase_value += 1;

        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let validator = DefaultShareValidator::new(MockPoolDifficulty::default())
            .for_chain(Chain::BitcoinCash)
            .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("does not match its header"), "{error}");
        assert!(error.contains("root"), "{error}");
        assert!(
            block_receiver_rx.try_recv().is_err(),
            "a bad copy must never be buffered or stored"
        );
        assert!(
            validation_rx.try_recv().is_err(),
            "a bad copy must never be validated, so never marked Invalid"
        );
        match block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a bad copy")
        {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(sender, peer_id);
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    /// One carried weak share's coinbase merkle branch changed.
    #[tokio::test]
    async fn a_copy_with_a_weak_shares_merkle_branch_altered_is_a_bad_copy() {
        let mut share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .weak_shares(vec![
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(1)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(2)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
            ])
            .build();
        let block_hash = share_block.block_hash();
        share_block.weak_shares[1].merkle_branch = vec![TxMerkleNode::from_byte_array([0x34; 32])];

        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let validator = DefaultShareValidator::new(MockPoolDifficulty::default())
            .for_chain(Chain::BitcoinCash)
            .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("does not match its header"), "{error}");
        assert!(error.contains("root"), "{error}");
        assert!(
            block_receiver_rx.try_recv().is_err(),
            "a bad copy must never be buffered or stored"
        );
        assert!(
            validation_rx.try_recv().is_err(),
            "a bad copy must never be validated, so never marked Invalid"
        );
        match block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a bad copy")
        {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(sender, peer_id);
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    /// One carried weak share's coinbase scriptSig changed.
    #[tokio::test]
    async fn a_copy_with_a_weak_shares_script_sig_altered_is_a_bad_copy() {
        let mut share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .weak_shares(vec![
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(1)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(2)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
            ])
            .build();
        let block_hash = share_block.block_hash();
        share_block.weak_shares[1].coinbase_script_sig = ScriptBuf::from_bytes(vec![0x52; 40]);

        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let validator = DefaultShareValidator::new(MockPoolDifficulty::default())
            .for_chain(Chain::BitcoinCash)
            .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("does not match its header"), "{error}");
        assert!(error.contains("root"), "{error}");
        assert!(
            block_receiver_rx.try_recv().is_err(),
            "a bad copy must never be buffered or stored"
        );
        assert!(
            validation_rx.try_recv().is_err(),
            "a bad copy must never be validated, so never marked Invalid"
        );
        match block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a bad copy")
        {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(sender, peer_id);
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    /// One carried weak share's coinbase proof changed: a midstate byte of
    /// its share header's proof.
    #[tokio::test]
    async fn a_copy_with_a_weak_shares_coinbase_proof_altered_is_a_bad_copy() {
        let mut share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .weak_shares(vec![
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(1)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(2)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
            ])
            .build();
        let block_hash = share_block.block_hash();
        share_block.weak_shares[1].header.coinbase_proof.midstate[0] ^= 0x01;

        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let validator = DefaultShareValidator::new(MockPoolDifficulty::default())
            .for_chain(Chain::BitcoinCash)
            .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("does not match its header"), "{error}");
        assert!(error.contains("root"), "{error}");
        assert!(
            block_receiver_rx.try_recv().is_err(),
            "a bad copy must never be buffered or stored"
        );
        assert!(
            validation_rx.try_recv().is_err(),
            "a bad copy must never be validated, so never marked Invalid"
        );
        match block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a bad copy")
        {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(sender, peer_id);
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    /// After a bad copy with an altered weak share is refused, the honest
    /// copy of the same share passes the gate and goes on to the block
    /// receiver, which stores and validates it.
    #[tokio::test]
    async fn the_honest_copy_after_an_altered_weak_share_copy_is_accepted() {
        let honest = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .weak_shares(vec![
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(1)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
                WeakShare {
                    header: TestShareBlockBuilder::new()
                        .share_owner(ShareOwner::CashP2pkh([0x11; 20]))
                        .nonce(2)
                        .build()
                        .header,
                    coinbase_script_sig: ScriptBuf::from_bytes(vec![0x51; 40]),
                    coinbase_value: 625_000_000,
                    merkle_branch: vec![TxMerkleNode::from_byte_array([0x33; 32])],
                },
            ])
            .build();
        let block_hash = honest.block_hash();
        let mut altered = honest.clone();
        altered.weak_shares[1].coinbase_value += 1;

        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .times(2)
            .returning(|_| false);
        let validator = DefaultShareValidator::new(MockPoolDifficulty::default())
            .for_chain(Chain::BitcoinCash)
            .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, _block_fetcher_rx) = create_block_fetcher_channel();
        let expected = honest.clone();
        let receiver = tokio::spawn(async move {
            match block_receiver_rx.recv().await {
                Some(BlockReceiverEvent::ShareBlockReceived {
                    share_block,
                    result_tx,
                }) => {
                    let _ = result_tx.send(Ok(ReceiveOutcome::Settled));
                    assert_eq!(share_block, expected);
                }
                _ => panic!("Expected the honest copy at the BlockReceiver"),
            }
        });

        let refused = handle_share_block(
            altered,
            PeerId::random(),
            &chain_store_handle,
            validation_tx.clone(),
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;
        let accepted = handle_share_block(
            honest,
            PeerId::random(),
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        assert!(refused.is_err());
        assert!(accepted.is_ok(), "{}", accepted.unwrap_err());
        receiver.await.unwrap();
        assert!(validation_rx.try_recv().is_err());
    }

    //* A share dated ahead of the local clock (rule A3, `Recoverable`). An
    //* honest peer whose clock runs fast relays such shares, so a share that
    //* is otherwise sound is dropped and its sender kept: the handler
    //* returns Ok, and only an Err makes the peer's service disconnect it.
    //* Being dated ahead must not shield a share that fails another rule.

    /// A share exactly `MAX_FUTURE_TIME_SECS` (120 s) ahead passes the gate
    /// and goes on to the BlockReceiver.
    #[tokio::test]
    async fn a_share_120_seconds_ahead_goes_on_to_the_block_receiver() {
        let share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .build();
        let block_hash = share_block.block_hash();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider.set_since_epoch(u64::from(share_block.header.time) - MAX_FUTURE_TIME_SECS);
        let validator = DefaultShareValidator::with_time_provider(
            MockPoolDifficulty::default(),
            Arc::new(time_provider),
        )
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, _block_fetcher_rx) = create_block_fetcher_channel();
        let receiver = tokio::spawn(async move {
            match block_receiver_rx.recv().await {
                Some(BlockReceiverEvent::ShareBlockReceived {
                    share_block,
                    result_tx,
                }) => {
                    let _ = result_tx.send(Ok(ReceiveOutcome::Settled));
                    share_block.block_hash()
                }
                _ => panic!("Expected the share at the BlockReceiver"),
            }
        });

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        assert!(result.is_ok(), "{}", result.unwrap_err());
        assert_eq!(receiver.await.unwrap(), block_hash);
    }

    /// A sound share 121 s ahead is dropped, never buffered or validated,
    /// and the handler returns Ok, so the sender is not disconnected. It is
    /// not delivered either: a fetch of it goes on.
    #[tokio::test]
    async fn a_share_121_seconds_ahead_is_dropped_and_its_sender_kept() {
        let share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .build();
        let block_hash = share_block.block_hash();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider
            .set_since_epoch(u64::from(share_block.header.time) - (MAX_FUTURE_TIME_SECS + 1));
        let validator = DefaultShareValidator::with_time_provider(
            MockPoolDifficulty::default(),
            Arc::new(time_provider),
        )
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        assert!(result.is_ok(), "{}", result.unwrap_err());
        assert!(
            block_receiver_rx.try_recv().is_err(),
            "a share ahead of the clock must never be buffered or stored"
        );
        assert!(
            validation_rx.try_recv().is_err(),
            "a share ahead of the clock must never be validated, so never marked Invalid"
        );
        match block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a share ahead of the clock")
        {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(sender, peer_id);
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
    }

    /// A share dropped 121 s ahead is accepted when offered again one second
    /// later, now 120 s ahead: dropping it stored nothing and left no mark
    /// against it, so it goes on to the BlockReceiver like any new share.
    #[tokio::test]
    async fn a_share_dropped_121_seconds_ahead_is_accepted_when_offered_again_a_second_later() {
        let share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .build();
        let block_hash = share_block.block_hash();
        let share_time = u64::from(share_block.header.time);
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .times(2)
            .returning(|_| false);
        let time_provider = TestTimeProvider::new(SystemTime::now());
        let mut clock = time_provider.clone();
        clock.set_since_epoch(share_time - (MAX_FUTURE_TIME_SECS + 1));
        let validator = DefaultShareValidator::with_time_provider(
            MockPoolDifficulty::default(),
            Arc::new(time_provider),
        )
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, _block_fetcher_rx) = create_block_fetcher_channel();

        let dropped = handle_share_block(
            share_block.clone(),
            PeerId::random(),
            &chain_store_handle,
            validation_tx.clone(),
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        assert!(dropped.is_ok(), "{}", dropped.unwrap_err());
        assert!(block_receiver_rx.try_recv().is_err());
        assert!(validation_rx.try_recv().is_err());

        clock.set_since_epoch(share_time - MAX_FUTURE_TIME_SECS);
        let receiver = tokio::spawn(async move {
            match block_receiver_rx.recv().await {
                Some(BlockReceiverEvent::ShareBlockReceived {
                    share_block,
                    result_tx,
                }) => {
                    let _ = result_tx.send(Ok(ReceiveOutcome::Settled));
                    share_block.block_hash()
                }
                _ => panic!("Expected the share at the BlockReceiver"),
            }
        });

        let accepted = handle_share_block(
            share_block,
            PeerId::random(),
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        assert!(accepted.is_ok(), "{}", accepted.unwrap_err());
        assert_eq!(receiver.await.unwrap(), block_hash);
    }

    /// A share 121 s ahead whose hash misses its own target is refused as
    /// before, so the sender is disconnected: the time cannot shield a share
    /// without proof of work.
    // Asserts PoW rejection, which the `sim` feature deliberately disables.
    #[cfg(not(feature = "sim"))]
    #[tokio::test]
    async fn a_share_121_seconds_ahead_without_proof_of_work_is_refused() {
        let share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x1d00_ffff))
            .build();
        let block_hash = share_block.block_hash();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider
            .set_since_epoch(u64::from(share_block.header.time) - (MAX_FUTURE_TIME_SECS + 1));
        let validator = DefaultShareValidator::with_time_provider(
            MockPoolDifficulty::default(),
            Arc::new(time_provider),
        )
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, _block_fetcher_rx) = create_block_fetcher_channel();

        let result = handle_share_block(
            share_block,
            PeerId::random(),
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("Invalid share header"), "{error}");
        assert!(error.contains("does not meet declared target"), "{error}");
        assert!(block_receiver_rx.try_recv().is_err());
        assert!(validation_rx.try_recv().is_err());
    }

    /// A share 121 s ahead whose coinbase proof does not bind its header to
    /// its proof of work is refused as before, so the sender is
    /// disconnected.
    #[tokio::test]
    async fn a_share_121_seconds_ahead_with_a_bad_coinbase_proof_is_refused() {
        let mut share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .payout_address(PayoutAddress::from(Address::p2pkh(
                PubkeyHash::from_byte_array([0x22; 20]),
                Network::Regtest,
            )))
            .bits(CompactTarget::from_consensus(0x2100_ffff))
            .build();
        share_block
            .template_merkle_branches
            .push(TxMerkleNode::from_byte_array([0x44; 32]));
        let block_hash = share_block.block_hash();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let mut time_provider = TestTimeProvider::new(SystemTime::now());
        time_provider
            .set_since_epoch(u64::from(share_block.header.time) - (MAX_FUTURE_TIME_SECS + 1));
        let validator = DefaultShareValidator::with_time_provider(
            MockPoolDifficulty::default(),
            Arc::new(time_provider),
        )
        .for_chain(Chain::BitcoinCash)
        .with_target_ceiling(CompactTarget::from_consensus(0x2100_ffff));
        let (validation_tx, mut validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, _block_fetcher_rx) = create_block_fetcher_channel();

        let result = handle_share_block(
            share_block,
            PeerId::random(),
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &validator,
        )
        .await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("Invalid coinbase proof"), "{error}");
        assert!(block_receiver_rx.try_recv().is_err());
        assert!(validation_rx.try_recv().is_err());
    }

    //* A copy with its weak shares pruned: whether it is taken depends on
    //* the share's depth, which the BlockReceiver knows, so the fetcher
    //* hears of it only after the BlockReceiver's answer.

    /// A pruned copy the BlockReceiver takes ends the fetch, once.
    #[tokio::test]
    async fn a_pruned_copy_that_is_taken_ends_the_fetch() {
        let mut share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .weak_shares(vec![test_weak_share_on(BlockHash::all_zeros(), 1)])
            .build();
        share_block.pruned_weak_shares = Some(PrunedWeakShares::of(&share_block.weak_shares));
        share_block.weak_shares.clear();
        let block_hash = share_block.block_hash();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let mut mock_validator = MockDefaultShareValidator::default();
        mock_validator
            .expect_validate_header_on_arrival()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_coinbase_proof()
            .returning(|_, _| Ok(()));
        mock_validator
            .expect_validate_block_size()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_body_matches_header()
            .returning(|_| Ok(()));
        let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();
        tokio::spawn(async move {
            if let Some(BlockReceiverEvent::ShareBlockReceived { result_tx, .. }) =
                block_receiver_rx.recv().await
            {
                let _ = result_tx.send(Ok(ReceiveOutcome::Settled));
            }
        });

        let result = handle_share_block(
            share_block,
            PeerId::random(),
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;

        assert!(result.is_ok(), "{}", result.unwrap_err());
        match block_fetcher_rx
            .try_recv()
            .expect("Expected BlockRequestCompleted for a pruned copy that was taken")
        {
            BlockFetcherEvent::BlockRequestCompleted(hash) => assert_eq!(hash, block_hash),
            other => panic!("Expected BlockRequestCompleted, got: {other}"),
        }
        assert!(block_fetcher_rx.try_recv().is_err());
    }

    /// A pruned copy the BlockReceiver drops, because the share is inside the
    /// payout depth, does not end the fetch: its sender has not delivered
    /// the block, and is kept.
    #[tokio::test]
    async fn a_pruned_copy_inside_the_payout_depth_is_not_a_delivery() {
        let mut share_block = TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x22; 20]))
            .weak_shares(vec![test_weak_share_on(BlockHash::all_zeros(), 1)])
            .build();
        share_block.pruned_weak_shares = Some(PrunedWeakShares::of(&share_block.weak_shares));
        share_block.weak_shares.clear();
        let block_hash = share_block.block_hash();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_share_block_exists()
            .with(eq(block_hash))
            .returning(|_| false);
        let mut mock_validator = MockDefaultShareValidator::default();
        mock_validator
            .expect_validate_header_on_arrival()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_coinbase_proof()
            .returning(|_, _| Ok(()));
        mock_validator
            .expect_validate_block_size()
            .returning(|_| Ok(()));
        mock_validator
            .expect_validate_body_matches_header()
            .returning(|_| Ok(()));
        let (validation_tx, _validation_rx) = validation_worker::create_validation_channel();
        let (block_receiver_handle, mut block_receiver_rx) = create_block_receiver_channel();
        let (block_fetcher_handle, mut block_fetcher_rx) = create_block_fetcher_channel();
        tokio::spawn(async move {
            if let Some(BlockReceiverEvent::ShareBlockReceived { result_tx, .. }) =
                block_receiver_rx.recv().await
            {
                let _ = result_tx.send(Ok(ReceiveOutcome::WeakSharesPruned));
            }
        });

        let peer_id = PeerId::random();
        let result = handle_share_block(
            share_block,
            peer_id,
            &chain_store_handle,
            validation_tx,
            &block_receiver_handle,
            &block_fetcher_handle,
            &mock_validator,
        )
        .await;

        assert!(result.is_ok(), "{}", result.unwrap_err());
        match block_fetcher_rx
            .try_recv()
            .expect("Expected BlockNotDelivered for a pruned copy that was dropped")
        {
            BlockFetcherEvent::BlockNotDelivered {
                blockhash,
                peer_id: sender,
            } => {
                assert_eq!(blockhash, block_hash);
                assert_eq!(sender, peer_id);
            }
            other => panic!("Expected BlockNotDelivered, got: {other}"),
        }
        assert!(block_fetcher_rx.try_recv().is_err());
    }
}
