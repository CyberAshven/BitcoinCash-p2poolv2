// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Three-node throwaway BCHN regtest cluster (`builder <-> relay <-> far`).
//!
//! All nodes use `-acceptnonstdtxn=0` and cookie RPC authentication so no
//! hardcoded credentials exist anywhere in the harness.

use crate::env_vars;
use crate::error::{ToolError, ToolResult};
use crate::process::{Signal, find_on_path, send_signal};
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient, BitcoindRpcError};
use serde_json::{Value, json};
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

/// Role of each node in the three-node line topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeRole {
    Builder,
    Relay,
    Far,
}

impl NodeRole {
    /// Short directory and log name for the node.
    pub fn name(self) -> &'static str {
        match self {
            Self::Builder => "builder",
            Self::Relay => "relay",
            Self::Far => "far",
        }
    }
}

/// Configuration for launching a throwaway regtest cluster.
#[derive(Debug, Clone)]
pub struct ClusterConfig {
    pub bitcoind_bin: PathBuf,
    pub upgrade_2027: bool,
    pub keep_datadir: bool,
}

/// RPC and P2P endpoints for the three running nodes.
#[derive(Debug, Clone)]
pub struct ClusterEndpoints {
    pub builder_rpc: BitcoinRpcConfig,
    pub builder_p2p: String,
    pub relay_rpc: BitcoinRpcConfig,
    pub far_rpc: BitcoinRpcConfig,
    pub node_version: String,
}

/// Locate BCHN's `bitcoind` from an explicit path, `BITCOIND_BIN`, or `PATH`.
pub fn find_bitcoind(explicit: Option<&Path>) -> ToolResult<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(from_env) = env_vars::optional_string("BITCOIND_BIN") {
        return Ok(PathBuf::from(from_env));
    }
    find_on_path("bitcoind").ok_or_else(|| {
        ToolError::message(
            "BCHN bitcoind not found; pass --bitcoind, set BITCOIND_BIN, or put it on PATH",
        )
    })
}

/// Pick an available loopback TCP port.
pub fn pick_free_port() -> ToolResult<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|source| ToolError::io("bind ephemeral port", Path::new("127.0.0.1:0"), source))?;
    let port = listener
        .local_addr()
        .map_err(|source| ToolError::io("read ephemeral port", Path::new("127.0.0.1:0"), source))?
        .port();
    Ok(port)
}

/// Build the command-line flags for one BCHN regtest node.
pub fn bitcoind_args(
    datadir: &Path,
    rpc_port: u16,
    p2p_port: u16,
    upgrade_2027: bool,
    now_unix: u64,
) -> Vec<String> {
    let mut args = vec![
        "-regtest".to_string(),
        "-server=1".to_string(),
        "-listen=1".to_string(),
        "-listenonion=0".to_string(),
        "-discover=0".to_string(),
        format!("-bind=127.0.0.1:{p2p_port}"),
        format!("-port={p2p_port}"),
        "-rpcbind=127.0.0.1".to_string(),
        format!("-rpcport={rpc_port}"),
        "-disablewallet=1".to_string(),
        "-acceptnonstdtxn=0".to_string(),
        format!("-datadir={}", datadir.display()),
    ];
    if upgrade_2027 {
        let activation = now_unix.saturating_sub(86_400);
        args.push(format!("-upgrade2027activationtime={activation}"));
        // A build without the upgrade's rules turns its RPC off once the
        // activation time is past.
        args.push("-expire=0".to_string());
    }
    args
}

/// Parse `<datadir>/regtest/.cookie` into `(username, password)`.
pub fn read_cookie(datadir: &Path) -> ToolResult<(String, String)> {
    let cookie_path = datadir.join("regtest").join(".cookie");
    let raw = fs::read_to_string(&cookie_path)
        .map_err(|source| ToolError::io("read RPC cookie", &cookie_path, source))?;
    let trimmed = raw.trim();
    let (user, pass) = trimmed.split_once(':').ok_or_else(|| {
        ToolError::message(format!("malformed RPC cookie in {}", cookie_path.display()))
    })?;
    Ok((user.to_string(), pass.to_string()))
}

struct NodeProcess {
    role: NodeRole,
    child: Child,
    datadir: Option<TempDir>,
    keep_datadir: bool,
}

pub(crate) fn stop_child(child: &mut Child) {
    if let Ok(None) = child.try_wait() {
        let pid = child.id();
        let _ = send_signal(&[pid], Signal::Terminate);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Ok(None) = child.try_wait() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl NodeProcess {
    fn stop(&mut self) {
        stop_child(&mut self.child);
        if self.keep_datadir
            && let Some(dir) = self.datadir.take()
        {
            let kept = dir.keep();
            eprintln!(
                "out_of_band_lab: kept {} datadir at {}",
                self.role.name(),
                kept.display()
            );
        }
    }
}

impl Drop for NodeProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Three connected throwaway BCHN regtest nodes.
pub struct RegtestCluster {
    nodes: Vec<NodeProcess>,
    endpoints: ClusterEndpoints,
}

impl RegtestCluster {
    /// Start `builder`, `relay`, and `far`, wait for RPC readiness, verify
    /// BCHN user agents, and wire `builder <-> relay <-> far`.
    pub async fn start(config: &ClusterConfig) -> ToolResult<Self> {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut nodes = Vec::with_capacity(3);
        let mut started_rpc = Vec::with_capacity(3);
        let mut p2p_addrs = Vec::with_capacity(3);

        for role in [NodeRole::Builder, NodeRole::Relay, NodeRole::Far] {
            let datadir = tempfile::Builder::new()
                .prefix(&format!("p2pool-oob-lab-{}-", role.name()))
                .tempdir()
                .map_err(|source| {
                    ToolError::io("create node datadir", Path::new("tempdir"), source)
                })?;
            let rpc_port = pick_free_port()?;
            let p2p_port = pick_free_port()?;
            let args = bitcoind_args(
                datadir.path(),
                rpc_port,
                p2p_port,
                config.upgrade_2027,
                now_unix,
            );
            let child = Command::new(&config.bitcoind_bin)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|source| ToolError::io("spawn bitcoind", &config.bitcoind_bin, source))?;
            let node_dir = datadir.path().to_path_buf();
            nodes.push(NodeProcess {
                role,
                child,
                datadir: Some(datadir),
                keep_datadir: config.keep_datadir,
            });
            let rpc = wait_for_rpc(&node_dir, rpc_port).await?;
            started_rpc.push(rpc);
            p2p_addrs.push(format!("127.0.0.1:{p2p_port}"));
        }

        let network_info = rpc_call(&started_rpc[0], "getnetworkinfo", Vec::new()).await?;
        let node_version = network_info["subversion"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if !node_version.contains("Bitcoin Cash Node") {
            return Err(ToolError::message(format!(
                "expected Bitcoin Cash Node, got {node_version}"
            )));
        }

        // Line topology: downstream dials upstream (far -> relay -> builder).
        rpc_call(
            &started_rpc[1],
            "addnode",
            vec![json!(p2p_addrs[0]), json!("onetry")],
        )
        .await?;
        rpc_call(
            &started_rpc[2],
            "addnode",
            vec![json!(p2p_addrs[1]), json!("onetry")],
        )
        .await?;
        wait_peers(&started_rpc[0], 1).await?;
        wait_peers(&started_rpc[1], 2).await?;
        wait_peers(&started_rpc[2], 1).await?;

        let endpoints = ClusterEndpoints {
            builder_rpc: started_rpc[0].clone(),
            builder_p2p: p2p_addrs[0].clone(),
            relay_rpc: started_rpc[1].clone(),
            far_rpc: started_rpc[2].clone(),
            node_version,
        };
        Ok(Self { nodes, endpoints })
    }

    /// Endpoints of the running cluster.
    pub fn endpoints(&self) -> &ClusterEndpoints {
        &self.endpoints
    }
}

impl Drop for RegtestCluster {
    fn drop(&mut self) {
        for node in self.nodes.iter_mut().rev() {
            node.stop();
        }
    }
}

/// Build an RPC client for `config`.
pub fn rpc_client(config: &BitcoinRpcConfig) -> ToolResult<BitcoindRpcClient> {
    BitcoindRpcClient::new(&config.url, &config.username, &config.password).map_err(|source| {
        ToolError::Rpc {
            method: "client setup".to_string(),
            source,
        }
    })
}

/// Execute a JSON-RPC call and return its raw result or RPC error.
pub async fn rpc_try(
    config: &BitcoinRpcConfig,
    method: &str,
    params: Vec<Value>,
) -> Result<Value, BitcoindRpcError> {
    let client = BitcoindRpcClient::new(&config.url, &config.username, &config.password)?;
    client.request(method, params).await
}

/// Execute a JSON-RPC call and fail if the node returns an error.
pub async fn rpc_call(
    config: &BitcoinRpcConfig,
    method: &str,
    params: Vec<Value>,
) -> ToolResult<Value> {
    rpc_try(config, method, params)
        .await
        .map_err(|source| ToolError::Rpc {
            method: method.to_string(),
            source,
        })
}

/// Wait until `node` reaches `expected_hash` as its best block and return the elapsed time.
pub async fn wait_tip_sync(
    config: &BitcoinRpcConfig,
    expected_hash: &str,
    timeout: Duration,
) -> ToolResult<Duration> {
    let client = rpc_client(config)?;
    let started = Instant::now();
    loop {
        if let Ok(best) = client
            .request::<Value>("getbestblockhash", Vec::new())
            .await
            && best.as_str() == Some(expected_hash)
        {
            return Ok(started.elapsed());
        }
        if started.elapsed() >= timeout {
            return Err(ToolError::message(format!(
                "node {} did not sync to block {expected_hash} within {timeout:?}",
                config.url
            )));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Wait until `node`'s mempool contains `txid` and return the elapsed time.
pub async fn wait_mempool_has(
    config: &BitcoinRpcConfig,
    txid: &str,
    timeout: Duration,
) -> ToolResult<Duration> {
    let client = rpc_client(config)?;
    let started = Instant::now();
    loop {
        if let Ok(pool) = client.request::<Value>("getrawmempool", Vec::new()).await
            && pool
                .as_array()
                .is_some_and(|entries| entries.iter().any(|entry| entry.as_str() == Some(txid)))
        {
            return Ok(started.elapsed());
        }
        if started.elapsed() >= timeout {
            return Err(ToolError::message(format!(
                "node {} did not receive mempool tx {txid} within {timeout:?}",
                config.url
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until `node` stores a double-spend proof for `txid`, returning the RPC object and elapsed time.
pub async fn wait_dsproof(
    config: &BitcoinRpcConfig,
    txid: &str,
    timeout: Duration,
) -> ToolResult<(Value, Duration)> {
    let client = rpc_client(config)?;
    let started = Instant::now();
    loop {
        if let Ok(proof) = client
            .request::<Value>("getdsproof", vec![json!(txid), json!(1)])
            .await
            && !proof.is_null()
        {
            return Ok((proof, started.elapsed()));
        }
        if started.elapsed() >= timeout {
            return Err(ToolError::message(format!(
                "node {} kept no double-spend proof for {txid} within {timeout:?}",
                config.url
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn wait_for_rpc(datadir: &Path, rpc_port: u16) -> ToolResult<BitcoinRpcConfig> {
    let url = format!("http://127.0.0.1:{rpc_port}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok((username, password)) = read_cookie(datadir) {
            let config = BitcoinRpcConfig {
                url: url.clone(),
                username,
                password,
            };
            if let Ok(info) = rpc_try(&config, "getblockchaininfo", Vec::new()).await
                && info["chain"].as_str() == Some("regtest")
            {
                return Ok(config);
            }
        }
        if Instant::now() >= deadline {
            return Err(ToolError::message(format!(
                "regtest node at {url} did not become ready within 30s"
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(crate) async fn wait_peers(config: &BitcoinRpcConfig, minimum: usize) -> ToolResult<()> {
    let client = rpc_client(config)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(peers) = client.request::<Value>("getpeerinfo", Vec::new()).await {
            let ready = peers
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .filter(|entry| entry["version"].as_u64().unwrap_or(0) > 0)
                        .count()
                })
                .unwrap_or(0);
            if ready >= minimum {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err(ToolError::message(format!(
                "regtest node at {} did not complete handshakes with {minimum} peers",
                config.url
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
