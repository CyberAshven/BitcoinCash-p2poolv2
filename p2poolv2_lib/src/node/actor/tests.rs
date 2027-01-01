use super::*;
use crate::accounting::payout::simple_pplns::SimplePplnsShare;
use crate::command::GetPplnsShareQuery;
use crate::shares::weak_pool::MAX_POOL_WEAK_SHARES;
use crate::test_utils::{TestLog, test_weak_share_on};
use bitcoin::hashes::Hash;
use std::str::FromStr;
use tokio::sync::mpsc;

#[tokio::test]
async fn test_node_handle_get_pplns_shares_sends_correct_command() {
    let (command_tx, mut command_rx) = mpsc::channel(32);
    let node_handle = NodeHandle {
        command_tx,
        share_transaction_pool: None,
        weak_pool: None,
    };

    let query = GetPplnsShareQuery {
        limit: 42,
        start_time: Some(1000),
        end_time: Some(2000),
    };

    // Spawn the get_pplns_shares call in a separate task
    let query_clone = query.clone();
    let handle = tokio::spawn(async move { node_handle.get_pplns_shares(query_clone).await });

    // Verify the correct command was sent
    if let Some(Command::GetPplnsShares(received_query, tx)) = command_rx.recv().await {
        assert_eq!(received_query.limit, query.limit);
        assert_eq!(received_query.start_time, query.start_time);
        assert_eq!(received_query.end_time, query.end_time);

        // Send back a test response
        let test_shares = vec![SimplePplnsShare::new(
            1,
            100,
            "addr1".to_string(),
            "worker1".to_string(),
            1500,
            "job1".to_string(),
            "extra1".to_string(),
            "nonce1".to_string(),
        )];
        let _ = tx.send(test_shares);
    } else {
        panic!("Expected GetPplnsShares command");
    }

    // Verify the result is returned correctly
    let shares = handle.await.unwrap();
    assert_eq!(shares.len(), 1);
    assert_eq!(shares[0].n_time, 1500);
}

#[tokio::test]
async fn test_node_handle_get_pplns_shares_channel_send_error() {
    // Create a channel with buffer size 0 and close the receiver
    let (command_tx, command_rx) = mpsc::channel(1);
    drop(command_rx); // Close the receiver to cause send error

    let node_handle = NodeHandle {
        command_tx,
        share_transaction_pool: None,
        weak_pool: None,
    };

    let query = GetPplnsShareQuery {
        limit: 10,
        start_time: None,
        end_time: None,
    };

    let result = node_handle.get_pplns_shares(query).await;
    assert_eq!(result.len(), 0);
}

/// Stop `workers` while one of them is busy: it blocks its thread, as one
/// that computes does, until `go_on` lets it go on after the stop has begun.
async fn stop_while_one_is_busy(
    workers: &mut JoinSet<Result<(), String>>,
    stop_first: &[AbortHandle],
    go_on: std::sync::mpsc::Sender<()>,
) -> Vec<WorkerExit> {
    let (exits, ()) = tokio::join!(stop_workers(workers, stop_first), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        go_on.send(()).unwrap();
    });
    exits
}

/// A worker that is busy when the stop comes hands over what it holds: the
/// worker it sends to ends after it. If both ended in one moment, it would
/// find a closed channel and log that as a fault.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_ends_a_worker_before_the_one_it_sends_to() {
    let (work_tx, mut work_rx) = mpsc::channel::<()>(1);
    let (busy_tx, busy_rx) = oneshot::channel();
    let (go_on_tx, go_on_rx) = std::sync::mpsc::channel::<()>();
    let (taken_tx, taken_rx) = oneshot::channel();
    let mut workers = JoinSet::new();
    let receiver = workers.spawn(async move {
        while work_rx.recv().await.is_some() {}
        Ok(())
    });
    let sender = workers.spawn(async move {
        busy_tx.send(()).unwrap();
        go_on_rx.recv().unwrap();
        taken_tx.send(work_tx.send(()).await.is_ok()).unwrap();
        Ok(())
    });
    busy_rx.await.unwrap();

    stop_while_one_is_busy(&mut workers, &[sender, receiver], go_on_tx).await;

    assert!(taken_rx.await.unwrap(), "the receiver ended first");
    assert!(workers.is_empty());
}

/// What goes wrong in a worker during the stop is handed back for the log. A
/// worker that was only aborted is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_fails_during_the_stop_is_reported() {
    let (busy_tx, busy_rx) = oneshot::channel();
    let (go_on_tx, go_on_rx) = std::sync::mpsc::channel::<()>();
    let mut workers = JoinSet::new();
    workers.spawn(std::future::pending());
    workers.spawn(async move {
        busy_tx.send(()).unwrap();
        go_on_rx.recv().unwrap();
        Err("store gone".to_string())
    });
    busy_rx.await.unwrap();

    let exits = stop_while_one_is_busy(&mut workers, &[], go_on_tx).await;

    assert!(matches!(exits.as_slice(), [Ok((_, Err(failure)))] if failure == "store gone"));
}

/// The emission worker has five seconds for the last shares.
#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_the_last_shares_but_not_without_end() {
    let (log, _guard) = TestLog::capture();
    let mut workers = JoinSet::new();
    let almost_late = LAST_SHARES_WAIT - Duration::from_millis(1);
    let slow = workers.spawn(async move {
        tokio::time::sleep(almost_late).await;
        Ok(())
    });
    let finish = CancellationToken::new();

    let exits = store_last_shares(&mut workers, &slow, &finish).await;

    assert!(finish.is_cancelled());
    assert!(matches!(exits.as_slice(), [Ok((_, Ok(())))]));
    assert_eq!(log.text(), "");

    let stuck = workers.spawn(std::future::pending());
    let began = tokio::time::Instant::now();
    let exits = store_last_shares(&mut workers, &stuck, &finish).await;

    assert!(exits.is_empty());
    assert_eq!(began.elapsed(), LAST_SHARES_WAIT);
    assert!(log.text().contains("are not stored after 5s"));
}

#[test]
fn test_confirmed_tip_progressed_when_tip_changed() {
    let previous_tip =
        BlockHash::from_str("00000000a3bbe4fd1da16a29dbdaba01cc35d6fc74ee17f794cf3aab94f7aaa0")
            .unwrap();
    let current_tip =
        BlockHash::from_str("0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb5")
            .unwrap();
    assert!(confirmed_tip_progressed(Some(previous_tip), current_tip));
}

#[test]
fn test_confirmed_tip_not_progressed_when_tip_unchanged() {
    let tip =
        BlockHash::from_str("00000000a3bbe4fd1da16a29dbdaba01cc35d6fc74ee17f794cf3aab94f7aaa0")
            .unwrap();
    assert!(!confirmed_tip_progressed(Some(tip), tip));
}

#[test]
fn test_confirmed_tip_not_progressed_without_baseline() {
    let tip =
        BlockHash::from_str("00000000a3bbe4fd1da16a29dbdaba01cc35d6fc74ee17f794cf3aab94f7aaa0")
            .unwrap();
    assert!(!confirmed_tip_progressed(None, tip));
}

fn weak_hash(index: u32) -> BlockHash {
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&index.to_le_bytes());
    BlockHash::from_byte_array(bytes)
}

#[test]
fn peer_sourced_weak_shares_are_one_inventory_and_a_local_one_is_pushed() {
    let listener = PeerId::random();
    let sources: Vec<PeerId> = (0..3).map(|_| PeerId::random()).collect();
    let mut pending = PendingWeakAnnouncements::new();
    let mut hashes = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let weak_share = test_weak_share_on(BlockHash::from_byte_array([9; 32]), index as u32 + 1);
        hashes.push(weak_share.pow_hash());
        let plan = plan_weak_share_relay(
            &mut pending,
            RelayWeakShare {
                weak_share,
                source: Some(*source),
            },
        );
        assert!(
            matches!(plan, WeakShareRelayPlan::Announce),
            "peer-sourced weak share {index} is announced, not pushed"
        );
    }

    let mut peers = sources.clone();
    peers.push(listener);
    let sent: Vec<(PeerId, Message)> = pending
        .flush(&peers)
        .into_iter()
        .map(|(peer, announced)| {
            (
                peer,
                Message::Inventory(InventoryMessage::WeakShareHashes(announced)),
            )
        })
        .collect();

    let listener_message = sent
        .iter()
        .find(|(peer, _)| *peer == listener)
        .map(|(_, message)| message.clone());
    assert_eq!(
        listener_message,
        Some(Message::Inventory(InventoryMessage::WeakShareHashes(
            hashes.clone()
        ))),
        "three peer-sourced hashes become one WeakShareHashes of three"
    );
    for (index, source) in sources.iter().enumerate() {
        let Some(Message::Inventory(InventoryMessage::WeakShareHashes(announced))) = sent
            .iter()
            .find(|(peer, _)| peer == source)
            .map(|(_, message)| message)
        else {
            panic!("source peer {index} was not offered an inventory");
        };
        assert!(
            !announced.contains(&hashes[index]),
            "source peer {index} is absent from the list that contains its hash"
        );
        assert_eq!(
            announced.len(),
            2,
            "source peer {index} is told the other two hashes"
        );
    }
    assert_eq!(pending.len(), 0, "a flush drops the hashes it announced");

    let local = test_weak_share_on(BlockHash::from_byte_array([8; 32]), 4);
    let local_hash = local.pow_hash();
    let plan = plan_weak_share_relay(
        &mut pending,
        RelayWeakShare {
            weak_share: local.clone(),
            source: None,
        },
    );
    assert_eq!(
        match plan {
            WeakShareRelayPlan::Push(weak_share) => Some(Message::WeakShare(weak_share)),
            WeakShareRelayPlan::Announce => None,
        },
        Some(Message::WeakShare(local)),
        "a source: None relay still sends Message::WeakShare"
    );
    assert!(
        !pending.contains(&local_hash),
        "a local weak share does not join the inventory"
    );
}

#[test]
fn the_announcement_queue_never_passes_the_pool_cap() {
    let mut pending = PendingWeakAnnouncements::new();
    let source = PeerId::random();
    let cap = MAX_POOL_WEAK_SHARES;
    for index in 0..(cap as u32 + 1) {
        pending.enqueue(weak_hash(index), source);
    }

    assert_eq!(
        pending.len(),
        cap,
        "queue length never passes MAX_POOL_WEAK_SHARES"
    );
    assert!(
        !pending.contains(&weak_hash(0)),
        "the oldest hash is dropped when the queue is past MAX_POOL_WEAK_SHARES"
    );
    assert!(
        pending.contains(&weak_hash(cap as u32)),
        "the newest hash is kept when the queue is past MAX_POOL_WEAK_SHARES"
    );
}

#[test]
fn test_sync_retry_rotates_through_four_peers_in_id_order() {
    //* The local id sorts before every peer, so the rotation starts at peers[0].
    let mut peers = vec![
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
    ];
    peers.sort_unstable();
    let local_peer_id = peers.remove(0);

    let first = next_sync_retry_peer(&peers, local_peer_id).unwrap();
    let second = next_sync_retry_peer(&peers, first).unwrap();
    let third = next_sync_retry_peer(&peers, second).unwrap();
    let fourth = next_sync_retry_peer(&peers, third).unwrap();

    assert_eq!(first, peers[0]);
    assert_eq!(second, peers[1]);
    assert_eq!(third, peers[2]);
    assert_eq!(fourth, peers[3]);
    assert_eq!(next_sync_retry_peer(&peers, fourth), Some(first));
}

#[test]
fn test_sync_retry_asks_all_eight_peers() {
    //* The local id sorts before every peer, so the rotation starts at peers[0].
    let mut peers = vec![
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
    ];
    peers.sort_unstable();
    let local_peer_id = peers.remove(0);

    let first = next_sync_retry_peer(&peers, local_peer_id).unwrap();
    let second = next_sync_retry_peer(&peers, first).unwrap();
    let third = next_sync_retry_peer(&peers, second).unwrap();
    let fourth = next_sync_retry_peer(&peers, third).unwrap();
    let fifth = next_sync_retry_peer(&peers, fourth).unwrap();
    let sixth = next_sync_retry_peer(&peers, fifth).unwrap();
    let seventh = next_sync_retry_peer(&peers, sixth).unwrap();
    let eighth = next_sync_retry_peer(&peers, seventh).unwrap();

    assert_eq!(first, peers[0]);
    assert_eq!(second, peers[1]);
    assert_eq!(third, peers[2]);
    assert_eq!(fourth, peers[3]);
    assert_eq!(fifth, peers[4]);
    assert_eq!(sixth, peers[5]);
    assert_eq!(seventh, peers[6]);
    assert_eq!(eighth, peers[7]);
    assert_eq!(next_sync_retry_peer(&peers, eighth), Some(first));
}

#[test]
fn test_sync_retry_starts_at_peer_after_local_peer_id() {
    //* The local id sorts between peers[1] and peers[2], so the first
    //* retry skips the lowest peer ids and asks peers[2].
    let mut peers = vec![
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
    ];
    peers.sort_unstable();
    let local_peer_id = peers.remove(2);

    assert_eq!(next_sync_retry_peer(&peers, local_peer_id), Some(peers[2]));
}

#[test]
fn test_sync_retry_returns_none_without_peers() {
    assert_eq!(next_sync_retry_peer(&[], PeerId::random()), None);
}

#[test]
fn test_sync_retry_continues_after_last_peer_disconnects() {
    let mut peers = vec![
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
    ];
    peers.sort_unstable();
    let disconnected = peers.remove(1);

    assert_eq!(next_sync_retry_peer(&peers, disconnected), Some(peers[1]));
}

#[test]
fn test_sync_retry_wraps_to_first_peer() {
    let mut peers = vec![PeerId::random(), PeerId::random(), PeerId::random()];
    peers.sort_unstable();

    assert_eq!(next_sync_retry_peer(&peers, peers[2]), Some(peers[0]));
}

#[test]
fn test_sync_retry_single_peer() {
    let peer = PeerId::random();

    assert_eq!(next_sync_retry_peer(&[peer], PeerId::random()), Some(peer));
    assert_eq!(next_sync_retry_peer(&[peer], peer), Some(peer));
}

#[test]
fn test_sync_retry_excluding_skips_refused_peers_until_cleared() {
    let mut peers = vec![PeerId::random(), PeerId::random(), PeerId::random()];
    peers.sort_unstable();
    let mut refused = HashSet::with_capacity(3);
    refused.insert(peers[0]);

    assert_eq!(
        next_sync_retry_peer_excluding(&peers, &refused, peers[2]),
        Some(peers[1])
    );
    assert_eq!(
        next_sync_retry_peer_excluding(&peers, &refused, peers[1]),
        Some(peers[2])
    );

    refused.insert(peers[1]);
    refused.insert(peers[2]);
    assert_eq!(
        next_sync_retry_peer_excluding(&peers, &refused, peers[0]),
        None
    );

    refused.remove(&peers[0]);
    assert_eq!(
        next_sync_retry_peer_excluding(&peers, &refused, peers[2]),
        Some(peers[0])
    );
}

#[test]
fn test_should_drop_getheaders_request_for_refused_and_stopped_states() {
    let refused_peer = PeerId::random();
    let other_peer = PeerId::random();
    let mut refused = HashSet::with_capacity(2);
    refused.insert(refused_peer);

    assert!(should_drop_getheaders_request(
        &refused_peer,
        &refused,
        false
    ));
    assert!(!should_drop_getheaders_request(
        &other_peer,
        &refused,
        false
    ));
    assert!(should_drop_getheaders_request(&other_peer, &refused, true));

    refused.remove(&refused_peer);
    assert!(!should_drop_getheaders_request(
        &refused_peer,
        &refused,
        false
    ));
}
