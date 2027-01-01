// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::signal::ShutdownReason;
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient, BitcoindRpcError};
use p2poolv2_api::NodeStage;
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::node::bitcoin_node_watch::{BitcoinNodeState, LOG_AGAIN_INTERVAL, POLL_INTERVAL};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{error, info, warn};

/// What both checks of the node's chain wait for ([`repeat_until_it_passes`]).
const SHOW_ITS_CHAIN: &str = "show that it is on the right chain";

/// `RPC_INVALID_PARAMETER`, BCHN's answer to `getblockhash` for a height
/// past its chain's tip.
const RPC_INVALID_PARAMETER: i32 = -8;

/// Wait before a node that P2Pool cannot use yet is asked again. Doubles
/// after each such answer up to `maximum`.
#[derive(Debug, Clone, Copy)]
pub struct SyncPoll {
    pub initial: Duration,
    pub maximum: Duration,
}

/// A synced node can say "syncing" for a moment (seen from Knuth on chipnet),
/// and the pool stands still until it is asked again, so the first questions
/// follow quickly. In a first sync, which takes hours, they come as often as
/// the dashboard's own, so mining starts soon after it says the node is synced.
pub const SYNC_POLL: SyncPoll = SyncPoll {
    initial: Duration::from_secs(1),
    maximum: POLL_INTERVAL,
};

impl SyncPoll {
    /// The wait that follows `wait` when P2Pool still cannot use the node.
    fn after(self, wait: Duration) -> Duration {
        (wait * 2).min(self.maximum)
    }
}

#[derive(Debug)]
pub enum PreflightError {
    NotSynced,
    Rpc(Box<dyn std::error::Error + Send + Sync>),
    ShutdownRequested,
    /// The node in `[bitcoinrpc]` is not BCHN on the configured Bitcoin Cash
    /// network. The text says what was found and what to do.
    NotBitcoinCash(String),
}

impl std::fmt::Display for PreflightError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PreflightError::NotSynced => write!(f, "Bitcoin node still in initial block download"),
            PreflightError::Rpc(e) => write!(f, "{e}"),
            PreflightError::ShutdownRequested => write!(
                f,
                "shutdown requested while waiting for Bitcoin node to sync"
            ),
            PreflightError::NotBitcoinCash(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for PreflightError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PreflightError::Rpc(e) => Some(e.as_ref()),
            PreflightError::NotSynced => None,
            PreflightError::ShutdownRequested => None,
            PreflightError::NotBitcoinCash(_) => None,
        }
    }
}

async fn check_synced(bitcoind: &BitcoindRpcClient) -> Result<(), PreflightError> {
    let is_in_ibd = bitcoind
        .in_initial_block_download()
        .await
        .map_err(|e| PreflightError::Rpc(e.into()))?;

    if is_in_ibd {
        return Err(PreflightError::NotSynced);
    }

    Ok(())
}

/// The network name as `bitcoin_cash_network` spells it in the config.
fn config_name(network: BitcoinCashNetwork) -> &'static str {
    match network {
        BitcoinCashNetwork::Mainnet => "mainnet",
        BitcoinCashNetwork::Chipnet => "chipnet",
        BitcoinCashNetwork::Regtest => "regtest",
        BitcoinCashNetwork::Scalenet => "scalenet",
    }
}

fn rpc_client(bitcoinrpc_config: &BitcoinRpcConfig) -> Result<BitcoindRpcClient, PreflightError> {
    BitcoindRpcClient::new(
        &bitcoinrpc_config.url,
        &bitcoinrpc_config.username,
        &bitcoinrpc_config.password,
    )
    .map_err(|e| PreflightError::Rpc(e.into()))
}

/// Refuse a node whose `getblockchaininfo` chain is none of the names
/// Bitcoin Cash nodes give `network` ([`BitcoinCashNetwork::node_chain_names`]:
/// `main` or `mainnet`, `chip` or `chipnet`, `regtest`), in any case.
///
/// Run before waiting for the node to sync, so a node on the wrong network
/// is refused at once instead of after its initial block download. A
/// Bitcoin, Bitcoin SV or eCash node can report the same name (`main`,
/// `mainnet`, `regtest`), so [`check_bitcoin_cash_block`] runs after the
/// sync.
async fn check_bitcoin_cash_chain_name(
    bitcoind: &BitcoindRpcClient,
    network: BitcoinCashNetwork,
) -> Result<(), PreflightError> {
    let info = bitcoind
        .getblockchaininfo()
        .await
        .map_err(|e| PreflightError::Rpc(e.into()))?;
    let names = network.node_chain_names();
    let name = config_name(network);
    match info.chain.as_deref() {
        Some(chain) if names.iter().any(|known| chain.eq_ignore_ascii_case(known)) => Ok(()),
        Some(chain) => Err(PreflightError::NotBitcoinCash(format!(
            "The node in [bitcoinrpc] is on chain \"{chain}\", but bitcoin_cash_network = \
             \"{name}\" needs a node on chain \"{}\". Point [bitcoinrpc] at a node on Bitcoin \
             Cash {name}, or set bitcoin_cash_network to the node's network.",
            names.join("\" or \"")
        ))),
        None => Err(PreflightError::NotBitcoinCash(
            "The node in [bitcoinrpc] reports no chain in getblockchaininfo. P2Pool on \
             Bitcoin Cash needs a node that names its network there."
                .to_string(),
        )),
    }
}

/// Refuse a node that lacks Bitcoin Cash's own block on `network`
/// ([`BitcoinCashNetwork::bch_only_block`]): a Bitcoin, Bitcoin SV or eCash
/// node, or a BCHN node on another test network. Run once the node has
/// synced, so it has the block. Regtest has no such block and is not checked.
async fn check_bitcoin_cash_block(
    bitcoind: &BitcoindRpcClient,
    network: BitcoinCashNetwork,
) -> Result<(), PreflightError> {
    let Some((height, expected)) = network.bch_only_block() else {
        info!("Regtest has no Bitcoin Cash only block to check the node against");
        return Ok(());
    };
    let name = config_name(network);
    match bitcoind.get_block_hash(height).await {
        Ok(hash) if hash == expected => {
            info!("The node is on Bitcoin Cash {name}: its block {height} is {expected}");
            Ok(())
        }
        Ok(hash) => Err(PreflightError::NotBitcoinCash(format!(
            "The node in [bitcoinrpc] has block {hash} at height {height}, but Bitcoin Cash \
             {name} has {expected}. The node follows another chain, such as Bitcoin, Bitcoin \
             SV or eCash. P2Pool will not mine for it: point [bitcoinrpc] at a BCHN node on \
             Bitcoin Cash {name}."
        ))),
        Err(BitcoindRpcError::RpcError {
            code: RPC_INVALID_PARAMETER,
            message,
        }) => Err(PreflightError::NotBitcoinCash(format!(
            "The node in [bitcoinrpc] has no block at height {height} ({message}), where \
             Bitcoin Cash {name} has {expected}, although it reports that it has synced. It is \
             not on Bitcoin Cash {name}: point [bitcoinrpc] at a BCHN node on that network."
        ))),
        Err(error) => Err(PreflightError::Rpc(error.into())),
    }
}

/// Check, before waiting for the node to sync, that the node in
/// `[bitcoinrpc]` reports BCHN's chain name for `network`.
pub async fn verify_bitcoin_cash_chain_name(
    bitcoinrpc_config: &BitcoinRpcConfig,
    network: BitcoinCashNetwork,
) -> Result<(), PreflightError> {
    let bitcoind = rpc_client(bitcoinrpc_config)?.without_failure_logs();
    check_bitcoin_cash_chain_name(&bitcoind, network).await
}

/// Check, once the node has synced, that the node in `[bitcoinrpc]` has
/// Bitcoin Cash's own block for `network`.
pub async fn verify_bitcoin_cash_block(
    bitcoinrpc_config: &BitcoinRpcConfig,
    network: BitcoinCashNetwork,
) -> Result<(), PreflightError> {
    let bitcoind = rpc_client(bitcoinrpc_config)?.without_failure_logs();
    check_bitcoin_cash_block(&bitcoind, network).await
}

/// Everything the start needs of the node in `[bitcoinrpc]` before P2Pool can
/// run beside it: an answer, the chain of `network` (`None` on Bitcoin, which
/// has no such check), and a finished sync. `node` is what
/// [`p2poolv2_lib::node::bitcoin_node_watch`] publishes.
///
/// Whatever the node answers is waited out, asking again after the waits of
/// `poll`. It can take days, and one unanswered question in that time must
/// not end it. A refused login or a node of another chain does not end it
/// either: both may be put right at that node, and the API that tells the
/// operator about them would end with the start. The log repeats them, and
/// `stage` holds what is wrong with the chain. A shutdown ends the wait,
/// whether it was asked for before this call or during it.
pub async fn wait_for_usable_bitcoin_node(
    bitcoinrpc_config: &BitcoinRpcConfig,
    network: Option<BitcoinCashNetwork>,
    node: watch::Receiver<BitcoinNodeState>,
    poll: SyncPoll,
    stage: &watch::Sender<NodeStage>,
    mut shutdown_rx: watch::Receiver<ShutdownReason>,
) -> Result<(), PreflightError> {
    let checks = async {
        wait_for_bitcoin_node_answer(node).await?;
        // A Bitcoin Cash node mines only for a Bitcoin Cash node on the
        // configured network: the chain name is checked before waiting for the
        // node to sync, and a block only Bitcoin Cash has once it has synced.
        if let Some(network) = network {
            repeat_until_it_passes(SHOW_ITS_CHAIN, poll, stage, || {
                verify_bitcoin_cash_chain_name(bitcoinrpc_config, network)
            })
            .await;
        }
        wait_for_bitcoin_node_synced(bitcoinrpc_config, poll, stage).await?;
        if let Some(network) = network {
            repeat_until_it_passes(SHOW_ITS_CHAIN, poll, stage, || {
                verify_bitcoin_cash_block(bitcoinrpc_config, network)
            })
            .await;
        }
        Ok(())
    };
    tokio::select! {
        biased;
        () = shutdown_requested(&mut shutdown_rx) => Err(PreflightError::ShutdownRequested),
        checked = checks => checked,
    }
}

/// Ends once a shutdown is asked for. One asked for before the receiver was
/// made counts too, which `changed` would not tell: an operator may press
/// Ctrl-C while the store opens.
pub(crate) async fn shutdown_requested(shutdown_rx: &mut watch::Receiver<ShutdownReason>) {
    //* An error means that nobody is left to ask for one.
    let _ = shutdown_rx
        .wait_for(|reason| *reason != ShutdownReason::None)
        .await;
}

/// Run `check` until it succeeds, again after each of the waits of `poll`.
/// What it waits for is logged every [`LOG_AGAIN_INTERVAL`], however short
/// they are: "Waiting for the Bitcoin node to `goal`". A node of another chain
/// is logged as an error and is the obstacle of `stage`, since it stays one
/// until somebody acts.
async fn repeat_until_it_passes<Check>(
    goal: &str,
    poll: SyncPoll,
    stage: &watch::Sender<NodeStage>,
    check: impl Fn() -> Check,
) where
    Check: Future<Output = Result<(), PreflightError>>,
{
    let mut next_log = Instant::now();
    let mut wait = poll.initial;
    while let Err(error) = check().await {
        let obstacle = match &error {
            PreflightError::NotBitcoinCash(reason) => Some(reason.clone()),
            _ => None,
        };
        if Instant::now() >= next_log {
            let waiting = format!(
                "Waiting for the Bitcoin node to {goal}, checking again in {}s: {error}",
                wait.as_secs()
            );
            if obstacle.is_some() {
                error!("{waiting}");
            } else {
                warn!("{waiting}");
            }
            next_log = Instant::now() + LOG_AGAIN_INTERVAL;
        }
        stage.send_modify(|stage| stage.obstacle = obstacle);
        tokio::time::sleep(wait).await;
        wait = poll.after(wait);
    }
    stage.send_modify(|stage| stage.obstacle = None);
}

/// Waits for the node in `[bitcoinrpc]` to answer for the first time, so that
/// a node that is still starting, is started after P2Pool or does not let
/// P2Pool in yet delays P2Pool's start instead of ending it.
async fn wait_for_bitcoin_node_answer(
    mut node: watch::Receiver<BitcoinNodeState>,
) -> Result<(), PreflightError> {
    node.wait_for(|node| node.report.is_some() && node.failure.is_none())
        .await
        .map_err(|error| PreflightError::Rpc(error.into()))?;
    Ok(())
}

/// Waits for the Bitcoin node to finish initial block download, asking
/// again after the waits of `poll` and logging progress, instead of failing
/// immediately.
///
/// The RPC client is built once and reused across polls. An error, such as
/// from a node that restarts while it syncs, is waited out like the sync
/// itself ([`repeat_until_it_passes`]).
pub async fn wait_for_bitcoin_node_synced(
    bitcoinrpc_config: &BitcoinRpcConfig,
    poll: SyncPoll,
    stage: &watch::Sender<NodeStage>,
) -> Result<(), PreflightError> {
    //* The wait is logged once per interval; the client would log every poll.
    let bitcoind = rpc_client(bitcoinrpc_config)?.without_failure_logs();
    repeat_until_it_passes("sync", poll, stage, || check_synced(&bitcoind)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use p2poolv2_api::StartStage;
    use p2poolv2_lib::node::bitcoin_node_watch::{
        BitcoinNodeFailure, BitcoinNodeReport, FailureKind,
    };
    use tokio::time::timeout;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_partial_json, header, method, path},
    };

    const FAST_POLL: SyncPoll = SyncPoll {
        initial: Duration::from_millis(10),
        maximum: Duration::from_millis(20),
    };

    async fn setup_mock_bitcoin_rpc() -> (MockServer, BitcoinRpcConfig) {
        let mock_server = MockServer::start().await;
        let config = BitcoinRpcConfig {
            url: mock_server.uri(),
            username: "testuser".to_string(),
            password: "testpass".to_string(),
        };
        (mock_server, config)
    }

    fn test_auth_header() -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", "testuser", "testpass"))
        )
    }

    #[tokio::test]
    async fn check_synced_returns_ok_when_not_in_ibd() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", test_auth_header().as_str()))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockchaininfo",
                "params": [],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "initialblockdownload": false,
                },
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let bitcoind = BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        )
        .unwrap();
        let result = check_synced(&bitcoind).await;
        assert!(result.is_ok(), "check_synced returned an error");
    }

    #[tokio::test]
    async fn check_synced_returns_err_when_in_ibd() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", test_auth_header().as_str()))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockchaininfo",
                "params": [],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "initialblockdownload": true,
                },
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let bitcoind = BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        )
        .unwrap();
        let result = check_synced(&bitcoind).await;
        assert!(
            result.is_err(),
            "check_synced should return error when in IBD"
        );
    }

    #[tokio::test]
    async fn wait_for_bitcoin_node_synced_retries_until_synced() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        // First two checks: still syncing
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", test_auth_header().as_str()))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockchaininfo",
                "params": [],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "initialblockdownload": true,
                },
                "error": null,
                "id": 0
            })))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&mock_server)
            .await;

        // After that: synced
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", test_auth_header().as_str()))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockchaininfo",
                "params": [],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "initialblockdownload": false,
                },
                "error": null,
                "id": 0
            })))
            .with_priority(2)
            .mount(&mock_server)
            .await;

        let stage = watch::Sender::new(NodeStage::now(StartStage::WaitingForBitcoinNode));
        let result = wait_for_bitcoin_node_synced(&bitcoinrpc_config, FAST_POLL, &stage).await;
        assert!(
            result.is_ok(),
            "wait_for_bitcoin_node_synced should eventually succeed once the node is synced"
        );
    }

    /// A node that warms up, `RPC_IN_WARMUP`, while P2Pool waits for its sync
    /// is waited out like the sync.
    #[tokio::test]
    async fn a_node_restarting_while_it_syncs_does_not_end_the_wait() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {"code": -28, "message": "Loading block index..."},
                "id": 0
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .with_priority(2)
            .mount(&mock_server)
            .await;

        let stage = watch::Sender::new(NodeStage::now(StartStage::WaitingForBitcoinNode));
        let result = wait_for_bitcoin_node_synced(&bitcoinrpc_config, FAST_POLL, &stage).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// Knuth, synced, says "syncing" for a moment at times. A pool that
    /// starts in that moment asks again after a second, not after minutes.
    #[tokio::test]
    async fn a_node_that_says_syncing_once_is_asked_again_within_seconds() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .with_priority(2)
            .expect(1)
            .mount(&mock_server)
            .await;

        let stage = watch::Sender::new(NodeStage::now(StartStage::WaitingForBitcoinNode));
        let result = timeout(
            Duration::from_secs(30),
            wait_for_bitcoin_node_synced(&bitcoinrpc_config, SYNC_POLL, &stage),
        )
        .await;

        assert!(matches!(result, Ok(Ok(()))), "{result:?}");
    }

    #[test]
    fn the_wait_for_a_syncing_node_doubles_up_to_ten_seconds() {
        let below = SYNC_POLL.after(Duration::from_secs(4));
        let at = SYNC_POLL.after(Duration::from_secs(5));
        let above = SYNC_POLL.after(Duration::from_secs(6));

        assert_eq!(below, Duration::from_secs(8));
        assert_eq!(at, Duration::from_secs(10));
        assert_eq!(above, Duration::from_secs(10));
    }

    /// Nothing listens at first, then the node refuses the login, then it
    /// answers.
    #[tokio::test]
    async fn a_node_that_answers_later_is_waited_for() {
        let (node_tx, node_rx) = watch::channel(BitcoinNodeState::default());
        let mut wait = tokio::spawn(wait_for_bitcoin_node_answer(node_rx));

        node_tx.send_replace(BitcoinNodeState {
            failure: Some(BitcoinNodeFailure {
                since: 1_000,
                reason: "connection refused".to_string(),
                kind: FailureKind::Silent,
            }),
            ..BitcoinNodeState::default()
        });
        assert!(timeout(Duration::from_millis(50), &mut wait).await.is_err());
        node_tx.send_replace(BitcoinNodeState {
            failure: Some(BitcoinNodeFailure {
                since: 1_000,
                reason: "HTTP error 401".to_string(),
                kind: FailureKind::LoginRefused,
            }),
            ..BitcoinNodeState::default()
        });
        assert!(timeout(Duration::from_millis(50), &mut wait).await.is_err());
        node_tx.send_replace(BitcoinNodeState {
            report: Some(BitcoinNodeReport::default()),
            ..BitcoinNodeState::default()
        });

        assert!(wait.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_shutdown_ends_the_wait() {
        let (_mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (_node_tx, node_rx) = watch::channel(BitcoinNodeState::default());
        let (shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::None);
        let stage = watch::Sender::new(NodeStage::now(StartStage::WaitingForBitcoinNode));
        let wait = tokio::spawn(async move {
            wait_for_usable_bitcoin_node(
                &bitcoinrpc_config,
                None,
                node_rx,
                SYNC_POLL,
                &stage,
                shutdown_rx,
            )
            .await
        });
        tokio::task::yield_now().await;

        shutdown_tx.send(ShutdownReason::Signal).unwrap();

        assert!(matches!(
            wait.await.unwrap(),
            Err(PreflightError::ShutdownRequested)
        ));
    }

    /// The operator pressed Ctrl-C while the store was opening, before the
    /// wait had its receiver. The signal task has ended by then, so no second
    /// one would come.
    #[tokio::test]
    async fn a_shutdown_from_before_the_wait_ends_it_too() {
        let (_mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (_node_tx, node_rx) = watch::channel(BitcoinNodeState::default());
        let shutdown_tx = watch::Sender::new(ShutdownReason::None);
        shutdown_tx.send_replace(ShutdownReason::Signal);
        let stage = watch::Sender::new(NodeStage::now(StartStage::WaitingForBitcoinNode));

        let wait = wait_for_usable_bitcoin_node(
            &bitcoinrpc_config,
            None,
            node_rx,
            SYNC_POLL,
            &stage,
            shutdown_tx.subscribe(),
        );

        assert!(matches!(
            timeout(Duration::from_secs(5), wait).await.unwrap(),
            Err(PreflightError::ShutdownRequested)
        ));
    }

    /// A node that is busy for a moment at the one question between two waits
    /// must not end a start that may have waited for days.
    #[tokio::test]
    async fn a_node_that_is_busy_at_the_chain_name_is_asked_again() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (_node_tx, node_rx) = watch::channel(BitcoinNodeState {
            report: Some(BitcoinNodeReport::default()),
            ..BitcoinNodeState::default()
        });
        let (_shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::None);
        let stage = watch::Sender::new(NodeStage::now(StartStage::WaitingForBitcoinNode));
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503).set_body_string("Work queue depth exceeded"))
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "method": "getblockchaininfo" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": { "chain": "regtest", "initialblockdownload": false },
                "error": null,
                "id": 0
            })))
            .expect(2)
            .mount(&mock_server)
            .await;

        let result = wait_for_usable_bitcoin_node(
            &bitcoinrpc_config,
            Some(BitcoinCashNetwork::Regtest),
            node_rx,
            FAST_POLL,
            &stage,
            shutdown_rx,
        )
        .await;

        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn a_node_that_is_busy_at_its_block_is_asked_again() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (_node_tx, node_rx) = watch::channel(BitcoinNodeState {
            report: Some(BitcoinNodeReport::default()),
            ..BitcoinNodeState::default()
        });
        let (_shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::None);
        let stage = watch::Sender::new(NodeStage::now(StartStage::WaitingForBitcoinNode));
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "method": "getblockchaininfo" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": { "chain": "scale", "initialblockdownload": false },
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "method": "getblockhash" }),
            ))
            .respond_with(ResponseTemplate::new(503).set_body_string("Work queue depth exceeded"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "method": "getblockhash" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": "00000000b711dc753130e5083888d106f99b920b1b8a492eb5ac41d40e482905",
                "error": null,
                "id": 0
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let result = wait_for_usable_bitcoin_node(
            &bitcoinrpc_config,
            Some(BitcoinCashNetwork::Scalenet),
            node_rx,
            FAST_POLL,
            &stage,
            shutdown_rx,
        )
        .await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// The stage says what is wrong with a node of another chain for as long
    /// as it answers, and one of the right chain in its place ends the wait.
    #[tokio::test]
    async fn a_node_of_another_chain_is_told_about_and_waited_out() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (_node_tx, node_rx) = watch::channel(BitcoinNodeState {
            report: Some(BitcoinNodeReport::default()),
            ..BitcoinNodeState::default()
        });
        let (_shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::None);
        let (stage_tx, mut stage_rx) =
            watch::channel(NodeStage::now(StartStage::WaitingForBitcoinNode));
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": { "chain": "main", "initialblockdownload": false },
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let wait = tokio::spawn(async move {
            wait_for_usable_bitcoin_node(
                &bitcoinrpc_config,
                Some(BitcoinCashNetwork::Regtest),
                node_rx,
                FAST_POLL,
                &stage_tx,
                shutdown_rx,
            )
            .await
        });
        let obstacle = stage_rx
            .wait_for(|stage| stage.obstacle.is_some())
            .await
            .unwrap()
            .obstacle
            .clone()
            .unwrap();
        assert!(obstacle.contains("is on chain \"main\""), "{obstacle}");

        mock_server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": { "chain": "regtest", "initialblockdownload": false },
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result = timeout(Duration::from_secs(5), wait)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(stage_rx.borrow().obstacle, None);
    }

    /// A made-up hash that is not Bitcoin Cash's block 661,648. It stands
    /// for what a Bitcoin, Bitcoin SV or eCash node answers at that height.
    const OTHER_CHAIN_BLOCK_HASH: &str =
        "0000000000000000000a9f7f4a8b4b5a0d32d5e6a4c6a1d1c1b2a2e2f3a4b5c6";

    #[tokio::test]
    async fn a_bchn_chipnet_node_passes_the_chain_name_check() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "chip", "initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_chain_name(&bitcoinrpc_config, BitcoinCashNetwork::Chipnet).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// BCHD 0.22.4 names its networks `mainnet` and `chipnet` and reports no
    /// `initialblockdownload`.
    #[tokio::test]
    async fn a_bchd_node_passes_the_chain_name_check() {
        for (chain, network) in [
            ("mainnet", BitcoinCashNetwork::Mainnet),
            ("chipnet", BitcoinCashNetwork::Chipnet),
        ] {
            let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
            Mock::given(method("POST"))
                .and(body_partial_json(
                    serde_json::json!({"method": "getblockchaininfo"}),
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "result": {"chain": chain, "blocks": 0, "headers": 0, "pruned": false},
                    "error": null,
                    "id": 0
                })))
                .mount(&mock_server)
                .await;

            let result = verify_bitcoin_cash_chain_name(&bitcoinrpc_config, network).await;

            assert!(result.is_ok(), "{chain}: {result:?}");
        }
    }

    /// Mounts a `getblockchaininfo` answer without `initialblockdownload`,
    /// as BCHD gives, and `template` as the answer to a Bitcoin Cash
    /// template request. The server answers while it is kept.
    async fn node_without_download_flag(
        template: serde_json::Value,
    ) -> (MockServer, BitcoindRpcClient) {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "chipnet", "blocks": 280000},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(serde_json::json!({
                "method": "getblocktemplate",
                "params": [{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(template))
            .mount(&mock_server)
            .await;
        let bitcoind = rpc_client(&bitcoinrpc_config).unwrap();
        (mock_server, bitcoind)
    }

    #[tokio::test]
    async fn a_node_without_the_download_flag_that_gives_a_template_is_synced() {
        let (_server, bitcoind) = node_without_download_flag(serde_json::json!({
            "result": {"height": 280001, "coinbasevalue": 312500000, "transactions": []},
            "error": null,
            "id": 0
        }))
        .await;

        let result = check_synced(&bitcoind).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// BCHD's answer to a template request while it downloads the chain.
    #[tokio::test]
    async fn a_node_without_the_download_flag_still_downloading_is_not_synced() {
        let (_server, bitcoind) = node_without_download_flag(serde_json::json!({
            "result": null,
            "error": {"code": -10, "message": "Bitcoin is downloading blocks..."},
            "id": 0
        }))
        .await;

        let result = check_synced(&bitcoind).await;

        assert!(
            matches!(result, Err(PreflightError::NotSynced)),
            "{result:?}"
        );
    }

    /// BCHN on testnet4 uses chipnet's genesis and CashAddr prefix, so only
    /// the chain name tells them apart before sync.
    #[tokio::test]
    async fn a_testnet4_node_is_refused_for_chipnet() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "test4", "initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_chain_name(&bitcoinrpc_config, BitcoinCashNetwork::Chipnet).await;

        let Err(PreflightError::NotBitcoinCash(reason)) = result else {
            panic!("a testnet4 node was not refused: {result:?}");
        };
        assert!(reason.contains("\"test4\""), "{reason}");
        assert!(reason.contains("\"chip\""), "{reason}");
    }

    #[tokio::test]
    async fn a_node_reporting_no_chain_is_refused() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_chain_name(&bitcoinrpc_config, BitcoinCashNetwork::Mainnet).await;

        assert!(matches!(result, Err(PreflightError::NotBitcoinCash(_))));
    }

    #[tokio::test]
    async fn a_bchn_mainnet_node_has_the_bitcoin_cash_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockhash",
                "params": [661648],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": "0000000000000000029e471c41818d24b8b74c911071c4ef0b4a0509f9b5a8ce",
                "error": null,
                "id": 0
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Mainnet).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// A Bitcoin, Bitcoin SV or eCash node also says chain "main"; its block
    /// at 661,648 gives it away.
    #[tokio::test]
    async fn a_node_on_another_chain_is_refused_by_its_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockhash"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": OTHER_CHAIN_BLOCK_HASH,
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Mainnet).await;

        let Err(PreflightError::NotBitcoinCash(reason)) = result else {
            panic!("a node on another chain was not refused: {result:?}");
        };
        assert!(reason.contains(OTHER_CHAIN_BLOCK_HASH), "{reason}");
        assert!(reason.contains("eCash"), "{reason}");
    }

    #[tokio::test]
    async fn a_node_without_the_block_height_is_refused() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockhash"}),
            ))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {"code": -8, "message": "Block height out of range"},
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Chipnet).await;

        let Err(PreflightError::NotBitcoinCash(reason)) = result else {
            panic!("a node without block 115252 was not refused: {result:?}");
        };
        assert!(reason.contains("115252"), "{reason}");
    }

    #[tokio::test]
    async fn a_bchn_scalenet_node_has_its_reorg_floor_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockhash",
                "params": [10000],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": "00000000b711dc753130e5083888d106f99b920b1b8a492eb5ac41d40e482905",
                "error": null,
                "id": 0
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Scalenet).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// Regtest blocks are local, so there is no Bitcoin Cash only block to
    /// ask for.
    #[tokio::test]
    async fn regtest_is_not_asked_for_a_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Regtest).await;

        assert!(result.is_ok(), "{result:?}");
    }
}
