// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Starts the out-of-band service (`[out_of_band]`, `docs/out-of-band/`).

use bitcoin::{NetworkKind, PrivateKey};
use p2poolv2_lib::address::bch_share::BchShareAddress;
use p2poolv2_lib::config::{
    BitcoinCashNetwork, Chain, Config, OutOfBandConfig, OutOfBandPreset, Parsed, PoolMode,
    StratumConfig, TemplateSource, parse_payout_address,
};
use p2poolv2_lib::node::relay_socket::wallet_relay_proxy;
use p2poolv2_lib::out_of_band::OutOfBandHandles;
use p2poolv2_lib::out_of_band::bar::BarSettings;
use p2poolv2_lib::out_of_band::envelope::EnvelopeSettings;
use p2poolv2_lib::out_of_band::mempool_feed::start_mempool_feed;
use p2poolv2_lib::out_of_band::node::RpcOutOfBandNode;
use p2poolv2_lib::out_of_band::notes::NotesNetwork;
use p2poolv2_lib::out_of_band::notes::book::NotesSettings;
use p2poolv2_lib::out_of_band::offer::{Offer, Price};
use p2poolv2_lib::out_of_band::proof::{PROOF_CHANNEL_CAPACITY, send_proofs};
use p2poolv2_lib::out_of_band::service::{OutOfBandHandle, OutOfBandSettings, run_out_of_band};
use p2poolv2_lib::out_of_band::template::Room;
use p2poolv2_lib::shares::bch_genesis::target_ceiling;
use p2poolv2_lib::shares::bch_script::dust_threshold_for_script_length;
use p2poolv2_lib::shares::bch_trade::TradeKey;
use p2poolv2_lib::shares::share_block::ShareHeader;
use p2poolv2_lib::stratum::node_p2p_listener::network_magic;
use p2poolv2_lib::stratum::work::notify::NotifyCmd;
use p2poolv2_lib::stratum::work::tracker::CoinbaseSize;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::info;

/// The service once it runs.
pub(crate) struct Started {
    /// What the template relay sends to, instead of the notifier.
    pub(crate) templates: mpsc::Sender<NotifyCmd>,
    /// What the API hands transactions to.
    pub(crate) handles: OutOfBandHandles,
    /// The part that trades transactions with the pool, for the P2P node to
    /// run.
    pub(crate) notes: NotesNetwork,
}

/// Start the service on a Bitcoin Cash P2Pool node whose templates hold
/// their transactions, sending to the notifier on `notify_tx`. `None` when
/// it is off. `genesis` is the share chain's genesis, and `coinbase_size`
/// where the notifier keeps the size of the pool's coinbase.
///
/// Proposals are checked on the first `[[submit_nodes]]` node when there is
/// one and `check_on_submit_node` is set: a proposal holds BCHN's main lock
/// while it runs.
pub(crate) fn start(
    config: &Config,
    stratum_config: &StratumConfig<Parsed>,
    bitcoin_cash_network: Option<BitcoinCashNetwork>,
    genesis: &ShareHeader,
    coinbase_size: CoinbaseSize,
    notify_tx: mpsc::Sender<NotifyCmd>,
) -> Result<Option<Started>, String> {
    let settings = &config.out_of_band;
    let Some(network) = bitcoin_cash_network else {
        return Ok(None);
    };
    if settings.preset == OutOfBandPreset::Off
        || stratum_config.chain != Chain::BitcoinCash
        || stratum_config.mode != PoolMode::P2poolv2
    {
        return Ok(None);
    }
    if stratum_config.template_source == TemplateSource::RpcLight {
        info!(
            "The out-of-band service is off: with template_source = \"rpc_light\" the node keeps the template's transactions, so a block with held ones cannot be checked"
        );
        return Ok(None);
    }
    let checks = match config.submit_nodes.first() {
        Some(submit_node) if settings.check_on_submit_node => submit_node,
        _ => &config.bitcoinrpc,
    };
    let node = RpcOutOfBandNode::new(&config.bitcoinrpc, checks)
        .map_err(|error| format!("cannot create its RPC clients: {error}"))?;
    let bar = read_bar(settings);
    let envelope = EnvelopeSettings {
        price_per_kb: settings.envelope_price_per_kb,
        max_claimed_bytes_per_block: settings.envelope_max_claimed_bytes_per_block,
    };
    let out_of_band_settings = OutOfBandSettings {
        bar: bar.clone(),
        room: read_room(settings),
        max_inputs: settings.max_inputs,
        max_held_bytes: settings.max_held_bytes,
        max_waiting_bytes: settings.max_waiting_bytes,
        max_unchecked_bytes: settings.max_unchecked_bytes,
        network,
        envelope,
        coinbase_size,
    };
    let relayer_key = match settings.relayer_key_path.as_deref() {
        Some(path) => Some(load_or_create_relayer_key(path, network)?),
        None => None,
    };
    let offer = read_offer(settings, network)?;
    let (service, commands) = OutOfBandHandle::new();
    let (notes, news) = NotesNetwork::new(
        service.clone(),
        NotesSettings {
            genesis: genesis.block_hash(),
            bar,
            envelope,
            max_payload_bytes: settings.max_held_bytes,
            offer,
            network,
        },
        target_ceiling(genesis.bits),
        relayer_key,
    );
    if let Some(address) = settings.zmqpubrawtx.as_deref() {
        start_mempool_feed(address, service.clone())?;
    } else {
        info!(
            "The out-of-band service has no zmqpubrawtx: a public spend of a held transaction's coin is found on the next template"
        );
    }
    let proofs = match stratum_config.node_p2p_address.as_deref() {
        Some(address) => {
            let (proofs_tx, proofs_rx) = mpsc::channel(PROOF_CHANNEL_CAPACITY);
            tokio::spawn(send_proofs(
                proofs_rx,
                address.to_string(),
                network_magic(bitcoin_cash_network, stratum_config.network),
                settings.double_spend_proof_message.clone(),
            ));
            Some(proofs_tx)
        }
        None => {
            info!(
                "The out-of-band service has no node_p2p_address: no double-spend proof is sent when a public payment spends a held transaction's P2PKH coin"
            );
            None
        }
    };
    let (templates, input) = mpsc::channel(crate::NOTIFY_CHANNEL_CAPACITY);
    tokio::spawn(run_out_of_band(
        Arc::new(node),
        out_of_band_settings,
        input,
        notify_tx,
        commands,
        proofs,
        Some(news),
    ));
    info!(
        "Out-of-band service on: proposals checked on {}",
        if std::ptr::eq(checks, &config.bitcoinrpc) {
            "[bitcoinrpc]"
        } else {
            "the first [[submit_nodes]] node"
        }
    );
    Ok(Some(Started {
        templates,
        handles: OutOfBandHandles {
            max_inputs: settings.max_inputs,
            service,
            notes: notes.handle.clone(),
            wallet_relay_proxy: wallet_relay_proxy(&config.network),
        },
        notes,
    }))
}

/// What the bar is worked out from.
fn read_bar(settings: &OutOfBandConfig) -> BarSettings {
    BarSettings {
        ordinary_fee_per_kb: settings.ordinary_fee_per_kb,
        round_trip: Duration::from_millis(settings.round_trip_ms),
        bandwidth_bits_per_second: settings.bandwidth_mbit.saturating_mul(1_000_000),
        hops: settings.hops,
        margin: settings.limits().margin,
        envelope_surcharge_percent: settings.envelope_surcharge_percent,
    }
}

/// How much of a template held payloads may take.
fn read_room(settings: &OutOfBandConfig) -> Room {
    let limits = settings.limits();
    Room {
        max_payloads: limits.max_payloads,
        max_check_time: Duration::from_millis(limits.max_check_ms),
        ..Room::default()
    }
}

/// What this node does for others with its dedicated relayer key: nothing
/// without one.
fn read_offer(settings: &OutOfBandConfig, network: BitcoinCashNetwork) -> Result<Offer, String> {
    let sats = settings.relay_price;
    let has_key = settings.relayer_key_path.is_some();
    let price = if sats == 0 {
        None
    } else if !has_key {
        return Err("relay_price needs a relayer key (relayer_key_path)".to_string());
    } else {
        let address = settings
            .relay_address
            .as_deref()
            .ok_or("relay_price needs relay_address, the address it is paid to")?;
        let script = parse_payout_address(
            address,
            Chain::BitcoinCash,
            network.legacy_network(),
            Some(network),
        )
        .map_err(|error| format!("relay_address: {error}"))?
        .script_pubkey();
        let least = dust_threshold_for_script_length(script.len());
        if sats < least {
            return Err(format!(
                "relay_price is {sats} satoshis: no node relays an output below {least}"
            ));
        }
        Some(Price { sats, script })
    };
    Ok(Offer {
        swaps: settings.relay_swap && has_key,
        price,
    })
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

/// The dedicated relayer key in the file at `path`, for a node that
/// announces for others. A missing file gets a new 32-byte secret key made
/// there with mode 600; an existing file must hold exactly 32 raw bytes.
/// The key is the node's own, never a wallet key or an exported wallet string.
fn load_or_create_relayer_key(path: &str, network: BitcoinCashNetwork) -> Result<TradeKey, String> {
    let path_ref = Path::new(path);
    let bytes = match fs::read(path_ref) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path_ref
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
            }
            let secret = PrivateKey::generate(network_kind(network));
            let secret_bytes = secret.inner.secret_bytes();
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(path_ref)
                .map_err(|error| format!("cannot create relayer_key_path {path}: {error}"))?;
            file.write_all(&secret_bytes)
                .map_err(|error| format!("cannot write relayer_key_path {path}: {error}"))?;
            file.sync_all()
                .map_err(|error| format!("cannot sync relayer_key_path {path}: {error}"))?;
            let key = TradeKey::new(secret);
            info!(
                "Made a new relayer key in {path} (mode 600) with share address {}. Point a miner's p2p= at that share address so the key owns shares in the last week; the key never leaves this node.",
                BchShareAddress::new(network.share_network(), key.pubkey_hash()).encode()
            );
            return Ok(key);
        }
        Err(error) => {
            return Err(format!("cannot read relayer_key_path {path}: {error}"));
        }
    };
    if bytes.len() != 32 {
        return Err(format!(
            "relayer_key_path {path} must hold a 32-byte secret key, not a wallet key export or other text"
        ));
    }
    let secret = PrivateKey::from_slice(&bytes, network_kind(network))
        .map_err(|_| format!("relayer_key_path {path} does not hold a valid 32-byte secret key"))?;
    let key = TradeKey::new(secret);
    info!(
        "Relaying for other miners is signed with the relayer key of {}: offers and notes count once it owns shares of the last week",
        BchShareAddress::new(network.share_network(), key.pubkey_hash()).encode()
    );
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::{NetworkKind, PrivateKey};
    use p2poolv2_lib::config::example_donation_cashaddr;
    use p2poolv2_lib::shares::bch_genesis::genesis_for_stratum;
    use p2poolv2_lib::test_utils::TRADE_SELLER_SECRET_KEY;

    /// Without it the pages of a hidden node would connect to the relays of
    /// the miners' wallets directly.
    #[tokio::test]
    async fn a_hidden_node_hands_its_proxy_to_the_wallet_connections() {
        let network = BitcoinCashNetwork::Regtest;
        let address = example_donation_cashaddr(network);
        let mut config = Config::load("../config.sample.toml").unwrap();
        config.stratum.chain = Chain::BitcoinCash;
        config.stratum.bitcoin_cash_network = Some(network);
        config.stratum.bootstrap_address = address.to_string();
        config.stratum.donation_address = Some(address.to_string());
        config.network.onion_only = true;
        config.network.tor_proxy = Some("127.0.0.1:9150".to_string());
        let config = config.with_bitcoin_cash_network_derived();
        let genesis = genesis_for_stratum(&config.stratum).unwrap();
        let (notify, _notified) = mpsc::channel(1);

        let started = start(
            &config,
            &config.stratum.clone().parse().unwrap(),
            Some(network),
            &genesis.header,
            CoinbaseSize::default(),
            notify,
        )
        .unwrap()
        .expect("the service is on by default");

        assert_eq!(started.handles.wallet_relay_proxy, config.network.tor_proxy);
    }

    #[test]
    fn the_relayer_key_is_made_once_and_read_from_its_file() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relayer.key");
        let path_text = path.to_str().unwrap();

        let first = load_or_create_relayer_key(path_text, BitcoinCashNetwork::Chipnet).unwrap();
        assert_eq!(fs::read(&path).unwrap().len(), 32);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let second = load_or_create_relayer_key(path_text, BitcoinCashNetwork::Chipnet).unwrap();
        assert_eq!(first.pubkey_hash(), second.pubkey_hash());

        // An existing file is read as it is, and a bad one is refused by
        // name without repeating what it holds.
        let key = PrivateKey::from_slice(&TRADE_SELLER_SECRET_KEY, NetworkKind::Test).unwrap();
        let raw_path = dir.path().join("supplied.key");
        fs::write(&raw_path, TRADE_SELLER_SECRET_KEY).unwrap();
        let read =
            load_or_create_relayer_key(raw_path.to_str().unwrap(), BitcoinCashNetwork::Chipnet)
                .unwrap();
        assert_eq!(read.pubkey_hash(), TradeKey::new(key).pubkey_hash());

        let bad_path = dir.path().join("not-a-key.wif");
        let wif = key.to_wif();
        fs::write(&bad_path, format!("{wif}\n")).unwrap();
        let error =
            load_or_create_relayer_key(bad_path.to_str().unwrap(), BitcoinCashNetwork::Chipnet)
                .err()
                .unwrap();
        assert!(error.contains("must hold a 32-byte secret key"), "{error}");
        assert!(error.contains(bad_path.to_str().unwrap()), "{error}");
        assert!(!error.contains(&wif), "{error}");

        // A missing path whose parent is a file is refused with its name.
        let no_dir = dir.path().join("not-a-directory");
        fs::write(&no_dir, b"x").unwrap();
        let blocked = no_dir.join("relayer.key");
        let error =
            load_or_create_relayer_key(blocked.to_str().unwrap(), BitcoinCashNetwork::Chipnet)
                .err()
                .unwrap();
        assert!(error.contains(blocked.to_str().unwrap()), "{error}");
    }

    /// A quote names the bar of a node with the default settings
    /// (`BarSettings::default`), so those have to be the config's.
    #[test]
    fn the_default_settings_are_the_librarys() {
        let settings = OutOfBandConfig::default();
        assert_eq!(read_bar(&settings), BarSettings::default());
        assert_eq!(read_room(&settings), Room::default());
    }

    #[test]
    fn a_preset_sets_the_margin_and_the_room() {
        let settings = OutOfBandConfig {
            preset: OutOfBandPreset::Careful,
            ..OutOfBandConfig::default()
        };
        assert_eq!(
            read_bar(&settings),
            BarSettings {
                margin: 10.0,
                ..BarSettings::default()
            }
        );
        assert_eq!(
            read_room(&settings),
            Room {
                max_payloads: 5,
                max_check_time: Duration::from_millis(250),
                coinbase: 0,
            }
        );
    }

    /// What a node does for others needs a relayer key, and a price also an
    /// address and an amount that a node relays, to the satoshi.
    #[test]
    fn the_offer_is_read_from_the_settings() {
        const ADDRESS: &str = "bchtest:qpm2qsznhks23z7629mms6s4cwef74vcwvqcw003ap";
        let read = |has_key: bool, relay_swap: bool, relay_price: u64, address: Option<&str>| {
            let settings = OutOfBandConfig {
                relayer_key_path: has_key.then(|| "relayer.key".to_string()),
                relay_swap,
                relay_price,
                relay_address: address.map(str::to_string),
                ..OutOfBandConfig::default()
            };
            read_offer(&settings, BitcoinCashNetwork::Chipnet)
        };
        assert!(read(false, true, 0, None).unwrap().is_empty());
        assert!(read(true, false, 0, Some(ADDRESS)).unwrap().is_empty());
        let offer = read(true, true, 0, None).unwrap();
        assert!(offer.swaps && offer.price.is_none());
        let offer = read(true, false, 546, Some(ADDRESS)).unwrap();
        let price = offer.price.unwrap();
        assert!(!offer.swaps && price.sats == 546 && price.script.is_p2pkh());

        for (has_key, price, address, reason) in [
            (false, 546, Some(ADDRESS), "relayer_key_path"),
            (true, 546, None, "relay_address"),
            (true, 545, Some(ADDRESS), "545"),
            (true, 546, Some("bitcoincash:qq"), "relay_address"),
        ] {
            let error = read(has_key, true, price, address).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }
}
