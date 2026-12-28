// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use p2poolv2_wallet::bch_share::{BchShareAddress, BchShareNetwork};
use std::io::Write;
use temp_env::{with_var, with_vars};
use tempfile::Builder;
use tokio_test::assert_err;

/// The node key sits beside the store unless `node_key_path` names a
/// file, and an ephemeral node keeps none.
#[test]
fn node_key_file_defaults_beside_the_store() {
    let mut network = NetworkConfig::default();
    assert_eq!(
        network.node_key_file("/var/lib/p2pool/store.db"),
        Some(std::path::PathBuf::from("/var/lib/p2pool").join(DEFAULT_NODE_KEY_FILE))
    );
    assert_eq!(
        network.node_key_file("store.db"),
        Some(std::path::PathBuf::from("").join(DEFAULT_NODE_KEY_FILE))
    );
    network.node_key_path = Some("/etc/p2poolv2/node.key".into());
    assert_eq!(
        network.node_key_file("/var/lib/p2pool/store.db"),
        Some(std::path::PathBuf::from("/etc/p2poolv2/node.key"))
    );
    network.ephemeral_node_key = true;
    assert_eq!(network.node_key_file("/var/lib/p2pool/store.db"), None);
}

/// The saved payout trees sit beside the store, not in it, so deleting the
/// store directory keeps them.
#[test]
fn payout_tree_folder_is_beside_the_store() {
    let mut store = StoreConfig {
        path: "/var/lib/p2pool/store.db".to_string(),
        pplns_ttl_days: 7,
        keep_whole_weak_shares: false,
    };
    assert_eq!(
        store.payout_tree_folder(),
        std::path::PathBuf::from("/var/lib/p2pool").join(DEFAULT_PAYOUT_TREE_FOLDER)
    );
    store.path = "store.db".to_string();
    assert_eq!(
        store.payout_tree_folder(),
        std::path::PathBuf::from("").join(DEFAULT_PAYOUT_TREE_FOLDER)
    );
}

/// The generated operator name sits beside the store, whatever
/// `ephemeral_node_key` says: it holds no peer identity.
#[test]
fn operator_name_file_sits_beside_the_store() {
    let mut network = NetworkConfig::default();
    assert_eq!(
        network.operator_name_file("/var/lib/p2pool/store.db"),
        std::path::PathBuf::from("/var/lib/p2pool").join(DEFAULT_OPERATOR_NAME_FILE)
    );
    assert_eq!(
        network.operator_name_file("store.db"),
        std::path::PathBuf::from("").join(DEFAULT_OPERATOR_NAME_FILE)
    );
    network.ephemeral_node_key = true;
    assert_eq!(
        network.operator_name_file("/var/lib/p2pool/store.db"),
        std::path::PathBuf::from("/var/lib/p2pool").join(DEFAULT_OPERATOR_NAME_FILE)
    );
}

/// `proxy_clearnet` dials through `tor_proxy`, so loading refuses it
/// without one, and an onion `onlynet` without `tor_proxy` or
/// `listen_onion`, whose service brings the default Tor SOCKS port. With
/// a proxy, an onion-only node dials onion peers alone, opens no
/// clearnet connection of its own and announces only onion addresses.
#[test]
fn tor_settings_without_a_tor_proxy_are_refused() {
    with_var("P2POOL_NETWORK__PROXY_CLEARNET", Some("true"), || {
        let Err(error) = Config::load("../config.sample.toml") else {
            panic!("proxy_clearnet without tor_proxy was accepted");
        };
        assert!(
            error.to_string().contains("proxy_clearnet needs tor_proxy"),
            "{error}"
        );
    });
    with_vars(
        [
            ("P2POOL_NETWORK__PROXY_CLEARNET", Some("true")),
            ("P2POOL_NETWORK__TOR_PROXY", Some("127.0.0.1:9050")),
        ],
        || {
            let config = Config::load("../config.sample.toml").unwrap();
            assert!(config.network.dials(PeerNetwork::Ipv4));
            assert!(!config.network.dials_clearnet_directly());
        },
    );

    let onlynet: Vec<PeerNetwork> = config::Config::builder()
        .add_source(config::File::from_str(
            "onlynet = [\"onion\"]",
            config::FileFormat::Toml,
        ))
        .build()
        .unwrap()
        .get("onlynet")
        .unwrap();
    assert_eq!(onlynet, vec![PeerNetwork::Onion]);
    let mut config = Config::load("../config.sample.toml").unwrap();
    assert!(!config.network.announces_no_clearnet());
    config.network.onlynet = Some(onlynet);
    config.network.listen_onion = false;
    assert_err!(config.validate_tor_proxy());
    config.network.listen_onion = true;
    config.validate_tor_proxy().unwrap();
    assert!(
        !config.network.dials(PeerNetwork::Onion),
        "not before the onion service brings the Tor SOCKS port"
    );
    assert!(config.network.onlynet_allows(PeerNetwork::Onion));
    config.network.tor_proxy = Some("127.0.0.1:9050".to_string());
    config.validate_tor_proxy().unwrap();
    assert!(config.network.dials(PeerNetwork::Onion));
    assert!(!config.network.dials(PeerNetwork::Ipv4));
    assert!(!config.network.dials_clearnet_directly());
    assert!(config.network.announces_no_clearnet());
    config.network.onlynet = Some(vec![PeerNetwork::Onion, PeerNetwork::Ipv6]);
    assert!(!config.network.announces_no_clearnet());
}

/// The sample config keeps the node's identity by default.
#[test]
fn the_sample_config_keeps_the_node_key() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert!(!config.network.ephemeral_node_key);
    assert!(config.network.node_key_path.is_none());
}

#[test]
fn test_config_builder() {
    let config = Config::load("../config.sample.toml").unwrap();
    let config = config
        .with_listen_address("127.0.0.1:8080".to_string())
        .with_dial_peers(vec![
            "peer1.example.com".to_string(),
            "peer2.example.com".to_string(),
        ])
        .with_max_pending_incoming(10)
        .with_max_pending_outgoing(10)
        .with_max_established_incoming(50)
        .with_max_established_outgoing(50)
        .with_max_established_per_peer(1)
        .with_store_path("/tmp/store".to_string())
        .with_stratum_hostname("stratum.example.com".to_string())
        .with_stratum_port(3333)
        .with_stratum_solo_address("bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr".to_string())
        .with_stratum_zmqpubhashblock("tcp://127.0.0.1:28332".to_string())
        .with_stratum_node_p2p_address(Some("127.0.0.1:8333".to_string()))
        .with_stratum_bootstrap_address("bcrt1qxyz123example456bitcoin789address".to_string())
        .with_start_difficulty(1)
        .with_minimum_difficulty(1)
        .with_maximum_difficulty(Some(100))
        .with_ignore_difficulty(Some(true))
        .with_bitcoinrpc_url("http://localhost:8332".to_string())
        .with_bitcoinrpc_username("testuser".to_string())
        .with_bitcoinrpc_password("testpass".to_string())
        .with_bitcoin_network(bitcoin::Network::Signet)
        .with_stats_dir("./logs/stats".to_string())
        .with_api_hostname("127.0.0.1".to_string())
        .with_api_port(3000)
        .with_api_auth_user(Some("admin".to_string()))
        .with_api_auth_token(Some("secret_token".to_string()));

    assert_eq!(config.network.listen_address, vec!["127.0.0.1:8080"]);
    assert_eq!(
        config.network.dial_peers,
        vec!["peer1.example.com", "peer2.example.com"]
    );
    assert_eq!(config.store.path, "/tmp/store");

    assert_eq!(config.stratum.hostname, "stratum.example.com");
    assert_eq!(config.stratum.port, Some(3333));
    assert_eq!(config.stratum.start_difficulty, 1);
    assert_eq!(config.stratum.minimum_difficulty, 1);
    assert_eq!(config.stratum.maximum_difficulty, Some(100));
    assert!(config.stratum.ignore_difficulty.unwrap());
    assert_eq!(
        config.stratum.solo_address,
        Some("bcrt1qe2qaq0e8qlp425pxytrakala7725dynwhknufr".to_string())
    );
    assert_eq!(
        config.stratum.zmqpubhashblock,
        "tcp://127.0.0.1:28332".to_string()
    );
    assert_eq!(
        config.stratum.node_p2p_address,
        Some("127.0.0.1:8333".to_string())
    );
    assert_eq!(
        config.stratum.bootstrap_address.to_string(),
        "bcrt1qxyz123example456bitcoin789address".to_string()
    );

    assert_eq!(config.bitcoinrpc.url, "http://localhost:8332");
    assert_eq!(config.bitcoinrpc.username, "testuser");
    assert_eq!(config.bitcoinrpc.password, "testpass");

    assert_eq!(config.network.max_pending_incoming, 10);
    assert_eq!(config.network.max_pending_outgoing, 10);
    assert_eq!(config.network.max_established_incoming, 50);
    assert_eq!(config.network.max_established_outgoing, 50);
    assert_eq!(config.network.max_established_per_peer, 1);
    assert_eq!(config.logging.stats_dir, "./logs/stats");

    // Test API config
    assert_eq!(config.api.hostname, "127.0.0.1");
    assert_eq!(config.api.port, 3000);
    assert_eq!(config.api.auth_user, Some("admin".to_string()));
    assert_eq!(config.api.auth_token, Some("secret_token".to_string()));

    // Test values from config.sample.toml
    assert_eq!(config.store.pplns_ttl_days, 7);
}

#[test]
fn test_config_store_background_settings() {
    let config = Config::load("../config.sample.toml")
        .unwrap()
        .with_pplns_ttl_days(9);

    assert_eq!(config.store.pplns_ttl_days, 9);
}

/// A node prunes whole weak shares at one payout depth unless its config
/// keeps them, as an explorer or an archive does.
#[test]
fn whole_weak_shares_are_pruned_unless_the_store_keeps_them() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert!(!config.store.keep_whole_weak_shares, "sample default");

    with_var("P2POOL_STORE__KEEP_WHOLE_WEAK_SHARES", Some("true"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert!(config.store.keep_whole_weak_shares, "archive setting");
    });
}

/// Characterisation tests for environment-variable overrides.
///
/// `Config::load` layers `config::Environment` with prefix `P2POOL` and
/// separator `_` over the TOML file. The separator is also what appears
/// inside many field names, so which keys are reachable is not obvious.
/// These tests pin the behaviour, because getting it wrong starts the node
/// with the wrong settings rather than failing.
#[test]
fn env_override_applies_to_a_nested_string_field() {
    with_var("P2POOL_LOGGING__LEVEL", Some("trace"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert_eq!(config.logging.level, "trace");
    });
}

/// Integers arrive from the environment as strings and have to be coerced.
#[test]
fn env_override_applies_to_a_nested_integer_field() {
    with_var("P2POOL_API__PORT", Some("59999"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert_eq!(config.api.port, 59999);
    });
}

/// Booleans are coerced from strings the same way integers are.
#[test]
fn env_override_applies_to_a_nested_bool_field() {
    with_var("P2POOL_LOGGING__CONSOLE", Some("false"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert_eq!(config.logging.console, Some(false));
    });
}

/// An Option<String> field is populated, not left None.
#[test]
fn env_override_applies_to_a_nested_option_field() {
    with_var("P2POOL_LOGGING__FILE", Some("/tmp/env.log"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert_eq!(config.logging.file, Some("/tmp/env.log".to_string()));
    });
}

/// A field whose own name contains an underscore is reachable, because the
/// nesting separator is `__` and single underscores stay part of the key.
///
/// With a single-underscore separator this override was silently discarded:
/// `P2POOL_STORE_PPLNS_TTL_DAYS` addressed `store.pplns.ttl.days`, which
/// does not exist, so the file value survived and nothing reported it.
#[test]
fn env_override_reaches_a_field_whose_name_contains_an_underscore() {
    with_var("P2POOL_STORE__PPLNS_TTL_DAYS", Some("99"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert_eq!(config.store.pplns_ttl_days, 99);
    });
}

/// The listen address is the other field docker-compose sets that a
/// single-underscore separator could not reach.
#[test]
fn env_override_reaches_the_network_listen_address() {
    with_var(
        "P2POOL_NETWORK__LISTEN_ADDRESS",
        Some("/ip4/10.0.0.1/tcp/6884"),
        || {
            let config = Config::load("../config.sample.toml").unwrap();
            assert_eq!(
                config.network.listen_address,
                vec!["/ip4/10.0.0.1/tcp/6884"]
            );
        },
    );
}

/// An environment variable is one string, so its addresses are separated by
/// commas.
#[test]
fn env_override_lists_several_listen_addresses() {
    with_var(
        "P2POOL_NETWORK__LISTEN_ADDRESS",
        Some("/ip4/0.0.0.0/tcp/6884,/ip6/::/tcp/6884"),
        || {
            let config = Config::load("../config.sample.toml").unwrap();
            assert_eq!(
                config.network.listen_address,
                vec!["/ip4/0.0.0.0/tcp/6884", "/ip6/::/tcp/6884"]
            );
        },
    );
}

/// dial_peers is optional, so it can be commented out of the config and
/// the node relies on DNS seeds alone.
#[test]
fn dial_peers_defaults_to_empty_when_absent() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert!(config.network.dial_peers.is_empty());
}

/// DNS seeds are on unless the operator turns them off.
#[test]
fn dns_seed_defaults_to_true_when_absent() {
    let config = Config::load("../config-bitcoin.sample.toml").unwrap();
    assert!(config.network.dns_seed);
}

/// The sample configs leave target_outgoing_peers commented out, so a
/// node keeps 16 outgoing peers unless its operator says otherwise.
#[test]
fn target_outgoing_peers_defaults_to_16_when_absent() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert_eq!(config.network.target_outgoing_peers, 16);
}

/// The sample config leaves `[electrum]` commented out, so the server is
/// off and every field takes its default.
#[test]
fn electrum_defaults_to_disabled_when_section_absent() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert!(!config.electrum.enabled);
    assert_eq!(config.electrum.hostname, "127.0.0.1");
    assert_eq!(config.electrum.port, 50001);
    assert_eq!(config.electrum.max_connections, 64);
}

#[test]
fn electrum_section_values_are_parsed() {
    let electrum: ElectrumConfig = config::Config::builder()
        .add_source(config::File::from_str(
            "enabled = true\nhostname = \"127.0.0.2\"\nport = 50101\nmax_connections = 8\n",
            config::FileFormat::Toml,
        ))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    assert!(electrum.enabled);
    assert_eq!(electrum.hostname, "127.0.0.2");
    assert_eq!(electrum.port, 50101);
    assert_eq!(electrum.max_connections, 8);
}

#[test]
fn out_of_band_is_on_with_the_lab_defaults_when_the_section_is_absent() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert_eq!(config.out_of_band, OutOfBandConfig::default());
    assert_eq!(config.out_of_band.preset, OutOfBandPreset::Balanced);
    assert_eq!(
        config.out_of_band.limits(),
        OutOfBandLimits {
            margin: 3.0,
            max_payloads: 20,
            max_check_ms: 1_000,
        }
    );
    assert!(config.out_of_band.check_on_submit_node);
    assert_eq!(config.out_of_band.zmqpubrawtx, None);
    assert_eq!(config.out_of_band.max_held_bytes, 8_000_000);
    assert_eq!(config.out_of_band.max_waiting_bytes, 8_000_000);
    assert_eq!(config.out_of_band.max_unchecked_bytes, 8_000_000);
    assert_eq!(config.out_of_band.max_inputs, 500);
    assert_eq!(config.out_of_band.ordinary_fee_per_kb, 1_000);
    assert_eq!(config.out_of_band.round_trip_ms, 115);
    assert_eq!(config.out_of_band.bandwidth_mbit, 100);
    assert_eq!(config.out_of_band.hops, 2);
    assert_eq!(config.out_of_band.envelope_surcharge_percent, 100);
    assert_eq!(config.out_of_band.envelope_price_per_kb, 1_000);
    assert_eq!(
        config.out_of_band.envelope_max_claimed_bytes_per_block,
        8_000_000
    );
    assert_eq!(
        config.out_of_band.double_spend_proof_message,
        "dsproof-beta"
    );
    assert_eq!(config.out_of_band.relayer_key_path, None);
    assert!(config.out_of_band.relay_swap);
    assert_eq!(config.out_of_band.relay_price, 0);
    assert_eq!(config.out_of_band.relay_address, None);
}

/// The `[out_of_band]` section that holds `text`.
fn read_out_of_band(text: &str) -> Result<OutOfBandConfig, config::ConfigError> {
    config::Config::builder()
        .add_source(config::File::from_str(text, config::FileFormat::Toml))
        .build()?
        .try_deserialize()
}

#[test]
fn out_of_band_section_values_are_parsed() {
    let out_of_band = read_out_of_band(
            "preset = \"off\"\nzmqpubrawtx = \"tcp://127.0.0.1:28332\"\ncheck_on_submit_node = false\n\
             max_held_bytes = 1000\nmax_waiting_bytes = 2000\nmax_unchecked_bytes = 3000\nmax_payloads = 2\nmax_check_ms = 50\nmax_inputs = 9\n\
             ordinary_fee_per_kb = 2000\nround_trip_ms = 50\nbandwidth_mbit = 1000\nhops = 3\n\
             margin = 1.5\nenvelope_surcharge_percent = 50\nenvelope_price_per_kb = 3000\n\
             envelope_max_claimed_bytes_per_block = 4000\ndouble_spend_proof_message = \"dsproof\"\n\
             relayer_key_path = \"/etc/p2poolv2/relayer.key.wif\"\n\
             relay_swap = false\nrelay_price = 20000\nrelay_address = \"bchtest:qq\"\n",
        )
        .unwrap();
    assert_eq!(
        out_of_band,
        OutOfBandConfig {
            preset: OutOfBandPreset::Off,
            zmqpubrawtx: Some("tcp://127.0.0.1:28332".to_string()),
            check_on_submit_node: false,
            max_held_bytes: 1_000,
            max_waiting_bytes: 2_000,
            max_unchecked_bytes: 3_000,
            max_payloads: Some(2),
            max_check_ms: Some(50),
            max_inputs: 9,
            ordinary_fee_per_kb: 2_000,
            round_trip_ms: 50,
            bandwidth_mbit: 1_000,
            hops: 3,
            margin: Some(1.5),
            envelope_surcharge_percent: 50,
            envelope_price_per_kb: 3_000,
            envelope_max_claimed_bytes_per_block: 4_000,
            double_spend_proof_message: "dsproof".to_string(),
            relayer_key_path: Some("/etc/p2poolv2/relayer.key.wif".to_string()),
            relay_swap: false,
            relay_price: 20_000,
            relay_address: Some("bchtest:qq".to_string()),
        }
    );
}

#[test]
fn the_max_earnings_preset_takes_more_for_less() {
    let out_of_band = read_out_of_band("preset = \"max_earnings\"").unwrap();
    assert_eq!(
        out_of_band.limits(),
        OutOfBandLimits {
            margin: 1.5,
            max_payloads: 50,
            max_check_ms: 2_000,
        }
    );
}

#[test]
fn the_careful_preset_takes_less_for_more() {
    let out_of_band = read_out_of_band("preset = \"careful\"").unwrap();
    assert_eq!(
        out_of_band.limits(),
        OutOfBandLimits {
            margin: 10.0,
            max_payloads: 5,
            max_check_ms: 250,
        }
    );
}

#[test]
fn a_value_set_by_hand_replaces_the_presets() {
    let out_of_band = read_out_of_band("preset = \"careful\"\nmargin = 4.0").unwrap();
    assert_eq!(
        out_of_band.limits(),
        OutOfBandLimits {
            margin: 4.0,
            max_payloads: 5,
            max_check_ms: 250,
        }
    );
}

#[test]
fn an_unknown_preset_is_refused() {
    let error = read_out_of_band("preset = \"greedy\"").unwrap_err();
    assert!(error.to_string().contains("greedy"), "{error}");
}

#[test]
fn env_override_sets_the_out_of_band_preset() {
    with_var("P2POOL_OUT_OF_BAND__PRESET", Some("careful"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert_eq!(config.out_of_band.preset, OutOfBandPreset::Careful);
    });
}

#[test]
fn env_override_sets_electrum_port() {
    with_var("P2POOL_ELECTRUM__PORT", Some("50999"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert_eq!(config.electrum.port, 50999);
    });
}

#[test]
fn test_config_builder_sets_electrum_fields() {
    let config = Config::load("../config.sample.toml")
        .unwrap()
        .with_electrum_enabled(true)
        .with_electrum_hostname("127.0.0.3".to_string())
        .with_electrum_port(50202);
    assert!(config.electrum.enabled);
    assert_eq!(config.electrum.hostname, "127.0.0.3");
    assert_eq!(config.electrum.port, 50202);
}

#[test]
fn env_override_disables_dns_seed() {
    with_var("P2POOL_NETWORK__DNS_SEED", Some("false"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert!(!config.network.dns_seed);
    });
}

/// A Bitcoin Cash node keeps `dns_seed` as set; its seeds are picked by
/// `bitcoin_cash_network`, so it never gets Bitcoin's.
#[test]
fn bitcoin_cash_load_keeps_dns_seed_as_set() {
    for (value, expected) in [("true", true), ("false", false)] {
        with_vars(
            [
                ("P2POOL_STRATUM__CHAIN", Some("bitcoin-cash")),
                ("P2POOL_STRATUM__BITCOIN_CASH_NETWORK", Some("mainnet")),
                ("P2POOL_NETWORK__DNS_SEED", Some(value)),
            ],
            || {
                let config = Config::load("../config.sample.toml").unwrap();
                assert_eq!(config.stratum.network, Network::Bitcoin);
                assert_eq!(config.network.dns_seed, expected);
            },
        );
    }
}

/// `dns_seed_hosts` is empty unless the file lists hostnames.
#[test]
fn dns_seed_hosts_load_from_the_file() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert!(config.network.dns_seed_hosts.is_empty());

    let sample = std::fs::read_to_string("../config.sample.toml")
        .unwrap()
        .replace("\r\n", "\n");
    let with_seeds = sample.replacen(
        "\n[network]\n",
        "\n[network]\ndns_seed_hosts = [\"seed.example.org\"]\n",
        1,
    );
    assert_ne!(with_seeds, sample, "the sample has a [network] table");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    std::fs::write(&path, with_seeds).unwrap();

    let config = Config::load(path.to_str().unwrap()).unwrap();
    assert_eq!(config.network.dns_seed_hosts, vec!["seed.example.org"]);
}

/// A single-underscore key no longer resolves, so an operator carrying the
/// old spelling forward gets the file value rather than a silent surprise
/// in a different field.
#[test]
fn env_override_ignores_the_old_single_underscore_spelling() {
    with_var("P2POOL_API_PORT", Some("59999"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert_ne!(config.api.port, 59999);
    });
}

/// The exact keys docker/docker-compose.p2poolv2.yml sets, asserted
/// together so the container and the config schema cannot drift apart.
///
/// Compose deliberately does not set `bitcoinrpc.url`. That is the
/// operator's, from the mounted config.toml: an override here would
/// silently contradict that file and fail late, against the wrong BCHN.
/// `env_override_reaches_the_network_listen_address` covers the one key
/// that used to be unreachable and now applies.
#[test]
fn env_overrides_used_by_docker_compose_all_apply() {
    temp_env::with_vars(
        [
            ("P2POOL_STRATUM__CHAIN", Some("bitcoin-cash")),
            ("P2POOL_STRATUM__BITCOIN_CASH_NETWORK", Some("regtest")),
            ("P2POOL_STORE__PATH", Some("/p2poolv2/data/regtest")),
            ("P2POOL_STRATUM__SV2_PORT", Some("3336")),
            ("P2POOL_API__PORT", Some("46884")),
            (
                "P2POOL_NETWORK__LISTEN_ADDRESS",
                Some("/ip4/0.0.0.0/tcp/6885,/ip6/::/tcp/6885"),
            ),
        ],
        || {
            let config = Config::load("../config.sample.toml").unwrap();
            assert_eq!(config.stratum.chain, Chain::BitcoinCash);
            assert_eq!(
                config.stratum.bitcoin_cash_network,
                Some(BitcoinCashNetwork::Regtest)
            );
            assert_eq!(config.stratum.network, Network::Regtest);
            assert_eq!(config.store.path, "/p2poolv2/data/regtest");
            assert_eq!(config.stratum.sv2_port, Some(3336));
            assert_eq!(config.api.port, 46884);
            assert_eq!(
                config.network.listen_address,
                ["/ip4/0.0.0.0/tcp/6885", "/ip6/::/tcp/6885"]
            );
        },
    );
}

/// The bitcoind endpoint must stay a passthrough in compose, never a
/// forced value.
#[test]
fn docker_compose_passes_the_bitcoind_endpoint_through_without_a_default() {
    let entries: Vec<&str> = include_str!("../../docker/docker-compose.p2poolv2.yml")
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("- P2POOL_"))
        .collect();
    let endpoint = entries
        .iter()
        .find(|line| line.contains("BITCOINRPC__URL"))
        .expect("compose should pass the bitcoind endpoint through");
    assert_eq!(
        *endpoint, "- P2POOL_BITCOINRPC__URL",
        "must be a bare passthrough, with no value or default"
    );
}

/// NETWORK drives both the Bitcoin Cash network and the store directory,
/// and is required rather than defaulted.
#[test]
fn docker_compose_requires_network_and_uses_it_for_bitcoin_cash_network_and_store() {
    let entries: Vec<&str> = include_str!("../../docker/docker-compose.p2poolv2.yml")
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("- P2POOL_"))
        .collect();
    let network = entries
        .iter()
        .find(|line| line.contains("STRATUM__BITCOIN_CASH_NETWORK"))
        .expect("compose should set bitcoin_cash_network from NETWORK");
    assert!(
        network.contains("${NETWORK:?"),
        "NETWORK must be required, not defaulted: {network}"
    );
    let store = entries
        .iter()
        .find(|line| line.contains("STORE__PATH"))
        .expect("compose should set the store path");
    assert!(
        store.contains("${NETWORK}"),
        "store path must follow the same NETWORK as the node: {store}"
    );
}

/// The compose stack is a Bitcoin Cash stack whatever the mounted config
/// says.
#[test]
fn docker_compose_sets_the_bitcoin_cash_chain() {
    let sets_chain = include_str!("../../docker/docker-compose.p2poolv2.yml")
        .lines()
        .map(str::trim)
        .any(|line| line == "- P2POOL_STRATUM__CHAIN=bitcoin-cash");
    assert!(sets_chain, "compose should set chain = bitcoin-cash");
}

/// Chipnet and mainnet BCHN never ship a known RPC password:
/// docker/bchn/entrypoint.sh adds one at start. Only regtest keeps the
/// public throwaway login, which config-docker.sample.toml uses.
#[test]
fn docker_bchn_ships_an_rpc_password_only_for_regtest() {
    let sets_password = |conf: &str| {
        conf.lines()
            .any(|line| line.trim_start().starts_with("rpcpassword"))
    };
    assert!(!sets_password(include_str!(
        "../../docker/bchn/bitcoin-chipnet.conf"
    )));
    assert!(!sets_password(include_str!(
        "../../docker/bchn/bitcoin-mainnet.conf"
    )));
    assert!(
        include_str!("../../docker/bchn/bitcoin-regtest.conf")
            .lines()
            .any(|line| line.trim() == "rpcpassword=p2pool")
    );
    with_var("P2POOL_BITCOINRPC__PASSWORD", None::<&str>, || {
        let config = Config::load("../config-docker.sample.toml").unwrap();
        assert_eq!(config.bitcoinrpc.password, "p2pool");
    });
}

/// The node gets BCHN's password from the volume BCHN writes it to,
/// mounted read-only, as the existing P2POOL_BITCOINRPC__PASSWORD
/// override, under the file name entrypoint.sh uses.
#[test]
fn docker_compose_hands_the_bchn_rpc_password_to_the_node() {
    let compose = include_str!("../../docker/docker-compose.p2poolv2.yml");
    assert!(
        compose
            .lines()
            .any(|line| line.trim() == "- bchn_rpc:/run/bchn-rpc:ro")
    );
    assert!(
        compose
            .contains("secret=\"/run/bchn-rpc/password-$${P2POOL_STRATUM__BITCOIN_CASH_NETWORK}\"")
    );
    assert!(compose.contains("export P2POOL_BITCOINRPC__PASSWORD"));
    let entrypoint = include_str!("../../docker/bchn/entrypoint.sh");
    assert!(entrypoint.contains("RPC_SECRET_DIR=${RPC_SECRET_DIR:-/run/bchn-rpc}"));
    assert!(entrypoint.contains("secret=\"$RPC_SECRET_DIR/password-$NETWORK\""));
    let compose = include_str!("../../docker/docker-compose.yml");
    assert!(
        compose
            .lines()
            .any(|line| line.trim() == "- bchn_rpc:/run/bchn-rpc")
    );
}

/// The override the compose stack sets replaces the sample's regtest
/// password.
#[test]
fn env_override_replaces_the_docker_sample_rpc_password() {
    with_var(
        "P2POOL_BITCOINRPC__PASSWORD",
        Some("4f1c0a9e7d2b6c38"),
        || {
            let config = Config::load("../config-docker.sample.toml").unwrap();
            assert_eq!(config.bitcoinrpc.password, "4f1c0a9e7d2b6c38");
        },
    );
}

/// config-docker.sample.toml is the image's default config and the
/// compose stack's default mount: a Bitcoin Cash regtest node.
#[test]
fn docker_sample_config_is_a_bitcoin_cash_regtest_node() {
    let config = Config::load("../config-docker.sample.toml").unwrap();
    assert_eq!(config.stratum.chain, Chain::BitcoinCash);
    assert_eq!(
        config.stratum.bitcoin_cash_network,
        Some(BitcoinCashNetwork::Regtest)
    );
    assert!(config.network.dns_seed);
}

/// Its CashAddr bootstrap address parses on regtest, so the node starts
/// from the sample unedited. It sets no donation_address, so it donates
/// nothing.
#[test]
fn docker_sample_config_parses() {
    let config = Config::load("../config-docker.sample.toml").unwrap();
    let parsed = config.stratum.parse().unwrap();
    assert_eq!(parsed.network, Network::Regtest);
    assert_eq!(parsed.version_mask, DEFAULT_VERSION_MASK);
    assert_eq!(parsed.donation, None);
    assert!(parsed.miner_donation_address().is_none());
}

/// The compose stack runs the node on the host's network and the sample
/// sets no API login, so the sample serves the API on the host's loopback
/// only.
#[test]
fn docker_sample_config_serves_the_api_on_loopback() {
    let config = Config::load("../config-docker.sample.toml").unwrap();
    assert_eq!(config.api.hostname, "127.0.0.1");
}

#[test]
fn node_chain_names_match_bchn_then_bchd() {
    assert_eq!(
        BitcoinCashNetwork::Mainnet.node_chain_names(),
        ["main", "mainnet"]
    );
    assert_eq!(
        BitcoinCashNetwork::Chipnet.node_chain_names(),
        ["chip", "chipnet"]
    );
    assert_eq!(BitcoinCashNetwork::Regtest.node_chain_names(), ["regtest"]);
}

/// BCHN `src/chainparams.cpp`, `CMainParams` checkpoint "Axion
/// activation", the first block after eCash split off.
#[test]
fn the_mainnet_bitcoin_cash_block_is_bchn_axion_checkpoint() {
    assert_eq!(
        BitcoinCashNetwork::Mainnet.bch_only_block(),
        Some((
            661_648,
            "0000000000000000029e471c41818d24b8b74c911071c4ef0b4a0509f9b5a8ce"
        ))
    );
}

/// BCHN `src/chainparams.cpp`, `CChipNetParams` checkpoint "Fork block
/// for chipnet", which testnet4 does not have.
#[test]
fn the_chipnet_bitcoin_cash_block_is_the_chipnet_fork_block() {
    assert_eq!(
        BitcoinCashNetwork::Chipnet.bch_only_block(),
        Some((
            115_252,
            "00000000040ba9641ba98a37b2e5ceead38e4e2930ac8f145c8094f94c708727"
        ))
    );
}

#[test]
fn regtest_has_no_bitcoin_cash_only_block() {
    assert_eq!(BitcoinCashNetwork::Regtest.bch_only_block(), None);
}

/// BCHN `src/chainparams.cpp`, `CScaleNetParams` checkpoint 10,000, the
/// height scalenet is reorged back to.
#[test]
fn the_scalenet_bitcoin_cash_block_is_its_reorg_floor_checkpoint() {
    assert_eq!(
        BitcoinCashNetwork::Scalenet.bch_only_block(),
        Some((
            10_000,
            "00000000b711dc753130e5083888d106f99b920b1b8a492eb5ac41d40e482905"
        ))
    );
    assert_eq!(BitcoinCashNetwork::Scalenet.node_chain_names(), ["scale"]);
}

/// Scalenet takes BCHN's test network address forms: the `bchtest`
/// CashAddr prefix and testnet's base58 versions and proof-of-work limit.
#[test]
fn scalenet_uses_the_test_network_address_forms() {
    assert_eq!(BitcoinCashNetwork::Scalenet.cashaddr_prefix(), "bchtest");
    assert_eq!(
        BitcoinCashNetwork::Scalenet.legacy_network(),
        Network::Testnet
    );
    assert_eq!(
        BitcoinCashNetwork::Scalenet.share_network(),
        BchShareNetwork::Scalenet
    );
    assert_eq!(
        BitcoinCashNetwork::from_share_network(BchShareNetwork::Scalenet),
        BitcoinCashNetwork::Scalenet
    );
}

#[test]
fn scalenet_is_read_from_the_config() {
    let config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .add_source(config::File::from_str(
            r#"
                [stratum]
                chain = "bitcoin-cash"
                bitcoin_cash_network = "scalenet"
                "#,
            config::FileFormat::Toml,
        ))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();

    assert_eq!(
        config.stratum.bitcoin_cash_network,
        Some(BitcoinCashNetwork::Scalenet)
    );
}

/// The default sample is a Bitcoin Cash chipnet node that names no
/// Bitcoin network and parses as shipped.
#[test]
fn the_default_sample_is_a_bitcoin_cash_chipnet_node() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert_eq!(config.stratum.chain, Chain::BitcoinCash);
    assert_eq!(
        config.stratum.bitcoin_cash_network,
        Some(BitcoinCashNetwork::Chipnet)
    );
    assert_eq!(config.stratum.network, Network::Testnet);
    assert!(config.network.dns_seed);
    assert_eq!(config.bitcoinrpc.url, "http://127.0.0.1:48332");

    let parsed = config.stratum.parse().unwrap();
    assert_eq!(parsed.donation, Some(DEFAULT_BITCOIN_CASH_DONATION));
    assert!(parsed.bootstrap_address_parsed.is_some());
}

/// Upstream's Bitcoin sample is kept, for Bitcoin mode.
#[test]
fn the_bitcoin_sample_is_a_bitcoin_signet_node() {
    let config = Config::load("../config-bitcoin.sample.toml").unwrap();
    assert_eq!(config.stratum.chain, Chain::Bitcoin);
    assert_eq!(config.stratum.network, Network::Signet);
    assert!(config.stratum.parse().is_ok());
}

/// A Bitcoin config must name its network; only Bitcoin Cash derives it.
#[test]
fn a_bitcoin_config_without_a_network_is_refused() {
    let sample = std::fs::read_to_string("../config-bitcoin.sample.toml").unwrap();
    let without_network: String = sample
        .lines()
        .filter(|line| !line.starts_with("network = "))
        .collect::<Vec<_>>()
        .join("\n");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    std::fs::write(&path, without_network).unwrap();

    let result = Config::load(path.to_str().unwrap());

    let Err(error) = result else {
        panic!("a Bitcoin config without network loaded");
    };
    assert!(error.to_string().contains("network is required"), "{error}");
}

/// The main and mini share chains merged, so a config still choosing one
/// is refused at start-up instead of being read as the merged chain.
#[test]
fn a_config_that_still_sets_bch_share_chain_is_refused() {
    let sample = std::fs::read_to_string("../config.sample.toml")
        .unwrap()
        .replace("\r\n", "\n");
    let with_share_chain = sample.replace(
        "\nbitcoin_cash_network = \"chipnet\"\n",
        "\nbitcoin_cash_network = \"chipnet\"\nbch_share_chain = \"main\"\n",
    );
    assert_ne!(with_share_chain, sample);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    std::fs::write(&path, with_share_chain).unwrap();

    let result = Config::load(path.to_str().unwrap());

    let Err(error) = result else {
        panic!("a config setting bch_share_chain loaded");
    };
    assert!(
        error
            .to_string()
            .contains("main and mini Bitcoin Cash share chains merged into one"),
        "{error}"
    );
}

/// The compose stack once set the share chain from the environment; that
/// is refused the same way.
#[test]
fn a_bch_share_chain_environment_override_is_refused() {
    temp_env::with_var("P2POOL_STRATUM__BCH_SHARE_CHAIN", Some("mini"), || {
        let Err(error) = Config::load("../config.sample.toml") else {
            panic!("P2POOL_STRATUM__BCH_SHARE_CHAIN was accepted");
        };
        assert!(
            error
                .to_string()
                .contains("bch_share_chain is no longer a setting"),
            "{error}"
        );
    });
}

/// A config that still sets the old `share_key_path` is refused: own-node
/// sending signs in the wallet now, and relaying uses `relayer_key_path`.
#[test]
fn a_config_that_still_sets_share_key_path_is_refused() {
    let sample = std::fs::read_to_string("../config.sample.toml")
        .unwrap()
        .replace("\r\n", "\n");
    let with_key = sample.replace(
        "# [out_of_band]",
        "[out_of_band]\nshare_key_path = \"/etc/p2poolv2/share-key.wif\"",
    );
    assert_ne!(with_key, sample);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    std::fs::write(&path, with_key).unwrap();
    let error = Config::load(path.to_str().unwrap()).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("share_key_path is no longer a setting"),
        "{message}"
    );
    assert!(message.contains("relayer_key_path"), "{message}");
}

#[test]
fn a_share_key_path_environment_override_is_refused() {
    temp_env::with_var(
        "P2POOL_OUT_OF_BAND__SHARE_KEY_PATH",
        Some("/etc/p2poolv2/share-key.wif"),
        || {
            let error = Config::load("../config.sample.toml").unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("share_key_path is no longer a setting"),
                "{error}"
            );
        },
    );
}

/// The sample config sets no `sv2_backward_compatible`, so nothing is
/// marked as ignored.
#[test]
fn a_config_without_sv2_backward_compatible_marks_nothing_ignored() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert!(!config.ignored_sv2_backward_compatible);
}

/// `sv2_backward_compatible` is no longer a setting. A config that still
/// sets it loads, and the key is marked as ignored so the node can warn.
#[test]
fn a_config_that_still_sets_sv2_backward_compatible_loads_and_marks_it_ignored() {
    let sample = std::fs::read_to_string("../config.sample.toml")
        .unwrap()
        .replace("\r\n", "\n");
    let with_retired_key = sample.replace(
        "\nbitcoin_cash_network = \"chipnet\"\n",
        "\nbitcoin_cash_network = \"chipnet\"\nsv2_backward_compatible = true\n",
    );
    assert_ne!(with_retired_key, sample);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    std::fs::write(&path, with_retired_key).unwrap();

    let config = Config::load(path.to_str().unwrap()).unwrap();

    assert!(config.ignored_sv2_backward_compatible);
}

/// A false value is ignored and marked the same way: the key itself is
/// what the node warns about.
#[test]
fn a_config_that_sets_sv2_backward_compatible_false_marks_it_ignored() {
    let sample = std::fs::read_to_string("../config.sample.toml")
        .unwrap()
        .replace("\r\n", "\n");
    let with_retired_key = sample.replace(
        "\nbitcoin_cash_network = \"chipnet\"\n",
        "\nbitcoin_cash_network = \"chipnet\"\nsv2_backward_compatible = false\n",
    );
    assert_ne!(with_retired_key, sample);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    std::fs::write(&path, with_retired_key).unwrap();

    let config = Config::load(path.to_str().unwrap()).unwrap();

    assert!(config.ignored_sv2_backward_compatible);
}

/// The environment override of the retired key is ignored and marked too.
#[test]
fn an_sv2_backward_compatible_environment_override_is_marked_ignored() {
    with_var(
        "P2POOL_STRATUM__SV2_BACKWARD_COMPATIBLE",
        Some("true"),
        || {
            let config = Config::load("../config.sample.toml").unwrap();
            assert!(config.ignored_sv2_backward_compatible);
        },
    );
}

#[test]
fn a_config_without_submit_nodes_has_no_extra_nodes() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert!(config.submit_nodes.is_empty());
}

#[test]
fn submit_nodes_are_read_in_file_order() {
    let config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .add_source(config::File::from_str(
            r#"
                [[submit_nodes]]
                url = "http://bchn-a.example:8332"
                username = "a"
                password = "secret-a"

                [[submit_nodes]]
                url = "http://bchn-b.example:8332"
                username = "b"
                password = "secret-b"
                "#,
            config::FileFormat::Toml,
        ))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();

    assert_eq!(config.submit_nodes.len(), 2);
    assert_eq!(config.submit_nodes[0].url, "http://bchn-a.example:8332");
    assert_eq!(config.submit_nodes[1].username, "b");
    assert_eq!(config.submit_nodes[1].password, "secret-b");
}

/// Both samples offer miners the code's default version rolling mask,
/// BIP 320's general purpose bits.
#[test]
fn sample_config_version_mask_is_the_default() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert_eq!(config.stratum.version_mask, DEFAULT_VERSION_MASK);
}

#[test]
fn test_config_from_env_vars() {
    with_var(
        "P2POOL_BITCOINRPC__URL",
        Some("http://bitcoin-from-env:8332"),
        || {
            // Load config from file first
            let config = Config::load("../config.sample.toml").unwrap();

            // Check that the environment variable overrides the config file value
            assert_eq!(config.bitcoinrpc.url, "http://bitcoin-from-env:8332");
        },
    );
}

#[test]
fn test_default_network_config() {
    let config = NetworkConfig::default();
    assert!(config.listen_address.is_empty());
    assert!(config.external_address.is_empty());
}

/// The `[network]` section with `addresses` and the settings it cannot do
/// without.
fn parse_network(addresses: &str) -> Result<NetworkConfig, config::ConfigError> {
    let section = format!(
        r#"
        {addresses}
        max_pending_incoming = 1
        max_pending_outgoing = 1
        max_established_incoming = 1
        max_established_outgoing = 1
        max_established_per_peer = 1
        max_workbase_per_second = 1
        max_userworkbase_per_second = 1
        max_miningshare_per_second = 1
        max_inventory_per_second = 1
        max_transaction_per_second = 1
        max_requests_per_second = 1
        dial_timeout_secs = 1
        "#
    );
    config::Config::builder()
        .add_source(config::File::from_str(&section, config::FileFormat::Toml))
        .build()?
        .try_deserialize()
}

#[test]
fn listen_and_external_address_accept_one_string() {
    let network = parse_network(
        r#"
        listen_address = "/ip4/0.0.0.0/tcp/6886"
        external_address = "/ip4/203.0.113.1/tcp/6886"
        "#,
    )
    .unwrap();
    assert_eq!(network.listen_address, vec!["/ip4/0.0.0.0/tcp/6886"]);
    assert_eq!(network.external_address, vec!["/ip4/203.0.113.1/tcp/6886"]);
}

#[test]
fn listen_and_external_address_accept_a_list() {
    let network = parse_network(
        r#"
        listen_address = ["/ip4/0.0.0.0/tcp/6886", "/ip6/::/tcp/6886"]
        external_address = ["/ip4/203.0.113.1/tcp/6886", "/ip6/2001:db8::1/tcp/6886"]
        "#,
    )
    .unwrap();
    assert_eq!(
        network.listen_address,
        vec!["/ip4/0.0.0.0/tcp/6886", "/ip6/::/tcp/6886"]
    );
    assert_eq!(
        network.external_address,
        vec!["/ip4/203.0.113.1/tcp/6886", "/ip6/2001:db8::1/tcp/6886"]
    );
}

#[test]
fn an_empty_listen_address_listens_on_nothing() {
    let network = parse_network("listen_address = \"\"").unwrap();
    assert!(network.listen_address.is_empty());
    assert!(network.external_address.is_empty());
}

/// As before lists were allowed, so a forgotten `listen_address` is noticed.
#[test]
fn a_missing_listen_address_is_refused() {
    let error = parse_network("").unwrap_err().to_string();
    assert!(error.contains("listen_address"), "{error}");
}

/// The built-in seed addresses follow the built-in DNS seeds, so a pool kept
/// apart with `dns_seed = false` or DNS seeds of its own stays apart; the
/// operator's own addresses are used, and `fixed_seeds` decides when set.
#[test]
fn seed_addresses_are_used_as_dns_seed_says_unless_set() {
    let own_address = "/ip4/203.0.113.1/tcp/6886";
    for (dns_seed, own_dns_seeds, addresses, fixed_seeds, expected) in [
        (true, vec![], vec![], None, true),
        (false, vec![], vec![], None, false),
        (true, vec!["seed.example.org"], vec![], None, false),
        (true, vec!["seed.example.org"], vec![], Some(true), true),
        (false, vec![], vec![own_address], None, true),
        (true, vec![], vec![], Some(false), false),
        (false, vec![], vec![], Some(true), true),
    ] {
        let network = NetworkConfig {
            dns_seed,
            dns_seed_hosts: own_dns_seeds.iter().map(ToString::to_string).collect(),
            fixed_seed_addresses: addresses.iter().map(ToString::to_string).collect(),
            fixed_seeds,
            ..NetworkConfig::default()
        };
        assert_eq!(
            network.uses_fixed_seeds(),
            expected,
            "dns_seed {dns_seed}, dns_seed_hosts {own_dns_seeds:?}, addresses {addresses:?}, fixed_seeds {fixed_seeds:?}"
        );
    }
}

/// Yggdrasil is dialed unless `onlynet` leaves it out or everything goes
/// through Tor.
#[test]
fn yggdrasil_is_dialed_unless_the_settings_rule_it_out() {
    let mut network = NetworkConfig::default();
    assert!(network.dials(PeerNetwork::Yggdrasil));

    network.onlynet = Some(vec![PeerNetwork::Yggdrasil]);
    assert!(network.dials(PeerNetwork::Yggdrasil));
    assert!(!network.dials_clearnet_directly());
    assert!(network.announces_no_clearnet());

    network.onlynet = Some(vec![PeerNetwork::Ipv6]);
    assert!(!network.dials(PeerNetwork::Yggdrasil));

    network.onlynet = None;
    network.tor_proxy = Some("127.0.0.1:9050".to_string());
    network.proxy_clearnet = true;
    assert!(!network.dials(PeerNetwork::Yggdrasil));
}

#[test]
fn yggdrasil_in_onlynet_is_refused_beside_proxy_clearnet() {
    let mut config = Config::load("../config.sample.toml").unwrap();
    config.network.tor_proxy = Some("127.0.0.1:9050".to_string());
    config.network.onlynet = Some(vec![PeerNetwork::Onion, PeerNetwork::Yggdrasil]);
    config.validate_tor_proxy().unwrap();
    config.network.proxy_clearnet = true;
    let error = config.validate_tor_proxy().unwrap_err().to_string();
    assert!(error.contains("yggdrasil"), "{error}");
}

#[test]
fn env_override_replaces_list_external_address_with_single_string() {
    with_var(
        "P2POOL_NETWORK__EXTERNAL_ADDRESS",
        Some("/ip4/203.0.113.9/tcp/6886"),
        || {
            let config = Config::load("../config.sample.toml").unwrap();
            assert_eq!(
                config.network.external_address,
                vec!["/ip4/203.0.113.9/tcp/6886"]
            );
        },
    );
}

/// A share address belongs to a network exactly when its prefix is the one
/// that network expects, so a network with no prefix can never accept one.
/// Caught at startup: otherwise the node runs and rejects every authorize,
/// forever, for a reason no miner can fix.
///
/// `miner_address` is unset here, which is an ordinary p2poolv2 setup --
/// miners supply their own with `p2p=`. So the network cannot be validated
/// through a configured address; it has to be checked on its own.
#[test]
fn parse_rejects_a_network_with_no_share_address_prefix() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.network = Network::Testnet;
    config.mode = PoolMode::P2poolv2;
    assert!(config.miner_address.is_none());

    let error = config.parse().expect_err("testnet v3 has no share prefix");
    assert!(
        error.message.contains("cannot be used for a share chain"),
        "unexpected message: {}",
        error.message
    );
}

/// Hydrapool is refused for what it is, whatever else the config says: on a
/// network a share chain node could not use, the refusal names Hydrapool.
#[test]
fn parse_refuses_hydrapool_on_an_unusable_network() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.network = Network::Testnet;
    config.mode = PoolMode::Hydrapool;
    config.miner_address = None;

    let error = config.parse().unwrap_err();

    assert!(
        error.message.contains("mode hydrapool is not available"),
        "unexpected message: {}",
        error.message
    );
}

/// Hydrapool is refused at startup on every chain: on Bitcoin Cash, before
/// any other Bitcoin Cash setting is read, and on Bitcoin too.
#[test]
fn bitcoin_cash_refuses_hydrapool_mode() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::BitcoinCash;
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
    config.mode = PoolMode::Hydrapool;

    let error = config.parse().unwrap_err();

    assert!(
        error.message.contains("mode hydrapool is not available"),
        "unexpected message: {}",
        error.message
    );
}

#[test]
fn bitcoin_refuses_hydrapool_mode() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::Bitcoin;
    config.mode = PoolMode::Hydrapool;

    let error = config.parse().unwrap_err();

    assert!(
        error.message.contains("mode hydrapool is not available"),
        "unexpected message: {}",
        error.message
    );
}

#[test]
fn bitcoin_cash_accepts_p2poolv2_mode() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::BitcoinCash;
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
    config.mode = PoolMode::P2poolv2;

    let result = config.parse();

    assert!(
        result
            .as_ref()
            .err()
            .is_none_or(|error| !error.message.contains("hydrapool")),
        "p2poolv2 mode must not be refused as hydrapool: {:?}",
        result.err().map(|error| error.message)
    );
}

#[test]
fn test_pool_signature_option() {
    // Test with None
    let config = StratumConfig::<Raw>::new_for_test_default();
    assert_eq!(config.pool_signature, None);

    // Test parsing preserves pool_signature
    let parsed = config.parse().unwrap();
    assert_eq!(parsed.pool_signature, None);

    // Test with Some value
    let mut config_with_sig = StratumConfig::<Raw>::new_for_test_default();
    config_with_sig.pool_signature = Some("MyPool 1.0".to_string());
    assert_eq!(
        config_with_sig.pool_signature,
        Some("MyPool 1.0".to_string())
    );

    // Test parsing preserves Some value
    let parsed_with_sig = config_with_sig.parse().unwrap();
    assert_eq!(
        parsed_with_sig.pool_signature,
        Some("MyPool 1.0".to_string())
    );
    assert_eq!(coinbase_tag_of(&parsed_with_sig).operator, "MyPool 1.0");

    // A signature too long for the operator line is cut, never refused.
    let mut config_with_sig = StratumConfig::<Raw>::new_for_test_default();
    config_with_sig.pool_signature =
        Some("MyPool 1.0 and some more bytes that do not fit".to_string());
    let tag = coinbase_tag_of(&config_with_sig.parse().unwrap());
    assert_eq!(tag.operator, "MyPool 1.0 and some more bytes that do n");
    assert!(change_of(&tag, coinbase_tag::TagName::Operator).is_some());
}

/// The coinbase tag of a parsed config on a node that reports no
/// subversion.
fn coinbase_tag_of(config: &StratumConfig<Parsed>) -> coinbase_tag::FittedCoinbaseTag {
    coinbase_tag::fit_coinbase_tag(config.coinbase_tag_names(None), b"zg690z")
}

/// What was done to the name `name` in `tag`.
fn change_of(tag: &coinbase_tag::FittedCoinbaseTag, name: coinbase_tag::TagName) -> Option<&str> {
    tag.changes
        .iter()
        .find(|change| change.name == name)
        .map(|change| change.change.as_str())
}

/// The old 16-byte limit is gone: an operator line of 24 characters is
/// taken.
#[test]
fn test_a_pool_signature_of_24_characters_is_accepted() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.pool_signature = Some("Longest-Operator-Name-24".to_string());
    let tag = coinbase_tag_of(&config.parse().unwrap());
    assert_eq!(tag.operator, "Longest-Operator-Name-24");
    assert_eq!(tag.changes, []);
}

#[test]
fn test_the_old_default_pool_signature_gives_the_unknown_operator() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.pool_signature = Some("P2Poolv2".to_string());
    assert_eq!(
        coinbase_tag_of(&config.parse().unwrap()).operator,
        "Unknown"
    );
}

#[test]
fn test_an_unset_pool_signature_gives_the_unknown_operator() {
    let config = StratumConfig::<Raw>::new_for_test_default();
    assert_eq!(
        coinbase_tag_of(&config.parse().unwrap()).operator,
        "Unknown"
    );
}

#[test]
fn test_a_pool_signature_with_an_email_starts_with_the_unknown_operator() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.pool_signature = Some("pool@example.com".to_string());
    let tag = coinbase_tag_of(&config.parse().unwrap());
    assert_eq!(tag.operator, "Unknown");
    assert!(
        change_of(&tag, coinbase_tag::TagName::Operator)
            .unwrap()
            .contains("'@'")
    );
}

#[test]
fn test_a_pool_signature_with_an_address_starts_with_the_unknown_operator() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.pool_signature = Some("qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a".to_string());
    let tag = coinbase_tag_of(&config.parse().unwrap());
    assert_eq!(tag.operator, "Unknown");
    assert!(
        change_of(&tag, coinbase_tag::TagName::Operator)
            .unwrap()
            .contains("may be an address")
    );
}

#[test]
fn test_a_node_label_is_kept() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.node_label = Some("node1".to_string());
    assert_eq!(coinbase_tag_of(&config.parse().unwrap()).node, "node1");
}

#[test]
fn test_an_unset_node_label_leaves_the_node_line_unknown() {
    let config = StratumConfig::<Raw>::new_for_test_default();
    assert_eq!(coinbase_tag_of(&config.parse().unwrap()).node, "Unknown");
}

#[test]
fn test_a_node_label_over_its_length_is_cut() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.node_label = Some("node-label".to_string());
    let tag = coinbase_tag_of(&config.parse().unwrap());
    assert_eq!(tag.node, "node-lab");
    assert!(
        change_of(&tag, coinbase_tag::TagName::NodeLabel)
            .unwrap()
            .contains("the 8 characters that fit")
    );
}

#[test]
fn test_a_node_label_with_a_url_is_left_out() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.node_label = Some("x.io/a".to_string());
    let tag = coinbase_tag_of(&config.parse().unwrap());
    assert_eq!(tag.node, "Unknown");
    assert!(
        change_of(&tag, coinbase_tag::TagName::NodeLabel)
            .unwrap()
            .contains("'/'")
    );
}

#[test]
fn test_parse_fails_donation_address_without_amount() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.donation_address = Some("tb1qyazxde6558qj6z3d9np5e6msmrspwpf6k0qggk".to_string());
    config.donation = None;
    let result = config.parse();
    assert_err!(&result);
    assert!(
        result
            .unwrap_err()
            .message
            .contains("donation_address and donation")
    );
}

#[test]
fn test_parse_fails_donation_amount_without_address() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.donation_address = None;
    config.donation = Some(50);
    let result = config.parse();
    assert_err!(&result);
    assert!(
        result
            .unwrap_err()
            .message
            .contains("donation_address and donation")
    );
}

#[test]
fn test_parse_fails_fee_address_without_amount() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.fee_address = Some("tb1qyazxde6558qj6z3d9np5e6msmrspwpf6k0qggk".to_string());
    config.fee = None;
    let result = config.parse();
    assert_err!(&result);
    assert!(result.unwrap_err().message.contains("fee_address and fee"));
}

#[test]
fn test_parse_fails_fee_amount_without_address() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.fee_address = None;
    config.fee = Some(200);
    let result = config.parse();
    assert_err!(&result);
    assert!(result.unwrap_err().message.contains("fee_address and fee"));
}

#[test]
fn test_parse_succeeds_with_both_donation_fields() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.donation_address = Some("tb1qyazxde6558qj6z3d9np5e6msmrspwpf6k0qggk".to_string());
    config.donation = Some(50);
    let parsed = config.parse().unwrap();
    assert!(parsed.donation_address_parsed.is_some());
    assert_eq!(parsed.donation, Some(50));
}

#[test]
fn test_parse_succeeds_with_both_fee_fields() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.fee_address = Some("tb1qyazxde6558qj6z3d9np5e6msmrspwpf6k0qggk".to_string());
    config.fee = Some(200);
    let parsed = config.parse().unwrap();
    assert!(parsed.fee_address_parsed.is_some());
    assert_eq!(parsed.fee, Some(200));
}

#[test]
fn test_parse_succeeds_with_neither_donation_nor_fee() {
    let config = StratumConfig::<Raw>::new_for_test_default();
    assert!(config.donation_address.is_none());
    assert!(config.donation.is_none());
    assert!(config.fee_address.is_none());
    assert!(config.fee.is_none());
    let parsed = config.parse().unwrap();
    assert!(parsed.donation_address_parsed.is_none());
    assert!(parsed.fee_address_parsed.is_none());
}

/// An unset maximum difficulty becomes the default cap, so no session can
/// ask for an unbounded difficulty.
#[test]
fn test_parse_fills_an_unset_maximum_difficulty_with_the_default() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.maximum_difficulty = None;
    let parsed = config.parse().unwrap();
    assert_eq!(parsed.maximum_difficulty, Some(DEFAULT_MAXIMUM_DIFFICULTY));
}

#[test]
fn test_parse_keeps_a_configured_maximum_difficulty() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.maximum_difficulty = Some(u64::MAX);
    let parsed = config.parse().unwrap();
    assert_eq!(parsed.maximum_difficulty, Some(u64::MAX));
}

#[test]
fn test_pool_mode_defaults_to_p2poolv2_when_absent() {
    let config = Config::load("../config.sample.toml").unwrap();
    assert_eq!(config.stratum.mode, PoolMode::P2poolv2);
}

#[test]
fn test_pool_mode_defaults_to_p2poolv2_in_test_helper() {
    let config = StratumConfig::<Raw>::new_for_test_default();
    assert_eq!(config.mode, PoolMode::P2poolv2);
}

#[test]
fn test_pool_mode_survives_parse() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.mode = PoolMode::P2poolv2;
    let parsed = config.parse().unwrap();
    assert_eq!(parsed.mode, PoolMode::P2poolv2);
}

#[test]
fn absent_chain_stays_on_bitcoin() {
    let config = Config::load("../config-bitcoin.sample.toml").unwrap();
    assert_eq!(config.stratum.chain, Chain::Bitcoin);
    assert_eq!(config.stratum.bitcoin_cash_network, None);
}

#[test]
fn bitcoin_cash_chipnet_accepts_a_matching_cashaddr_payout() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::BitcoinCash;
    config.sv2_port = Some(3336);
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
    config.bootstrap_address = "bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t".to_string();

    let parsed = config.parse().unwrap();
    assert_eq!(parsed.chain, Chain::BitcoinCash);
    assert_eq!(
        parsed.bitcoin_cash_network,
        Some(BitcoinCashNetwork::Chipnet)
    );
    assert_eq!(
        parsed.bootstrap_address().script_pubkey().as_bytes(),
        [
            0xa9, 0x14, 0xf5, 0xbf, 0x48, 0xb3, 0x97, 0xda, 0xe7, 0x0b, 0xe8, 0x2b, 0x3c, 0xca,
            0x47, 0x93, 0xf8, 0xeb, 0x2b, 0x6c, 0xda, 0xc9, 0x87,
        ]
    );
}

#[test]
fn bitcoin_cash_accepts_a_share_address_and_rejects_a_payout_address() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::BitcoinCash;
    config.sv2_port = Some(3336);
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
    config.bootstrap_address = "bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t".to_string();
    config.miner_address =
        Some(BchShareAddress::new(BchShareNetwork::Chipnet, [0x22; 20]).encode());
    let parsed = config.parse().unwrap();
    assert_eq!(
        parsed.bch_miner_address().map(|address| address.hash),
        Some([0x22; 20])
    );
    assert!(parsed.miner_address().is_none());

    let mut payout_as_share = StratumConfig::<Raw>::new_for_test_default();
    payout_as_share.chain = Chain::BitcoinCash;
    payout_as_share.sv2_port = Some(3336);
    payout_as_share.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
    payout_as_share.bootstrap_address =
        "bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t".to_string();
    payout_as_share.miner_address =
        Some("bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t".to_string());
    assert!(payout_as_share.parse().is_err());
}

#[test]
fn bitcoin_cash_rejects_a_bitcoin_witness_payout() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::BitcoinCash;
    config.sv2_port = Some(3336);
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);

    let error = config.parse().unwrap_err();
    assert!(
        error
            .message
            .contains("Invalid Bitcoin Cash payout address"),
        "unexpected message: {}",
        error.message
    );
}

#[test]
fn bitcoin_cash_requires_its_network() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::BitcoinCash;
    config.sv2_port = Some(3336);

    let error = config.parse().unwrap_err();
    assert!(
        error
            .message
            .contains("bitcoin_cash_network is required when chain is bitcoin-cash"),
        "unexpected message: {}",
        error.message
    );
}

/// The stratum config of a node on `network`, Stratum V2 on 3336, as
/// [`StratumConfig::new_for_test_default`] sets it: Bitcoin signet for
/// `None`, else Bitcoin Cash.
fn listener_config(network: Option<BitcoinCashNetwork>) -> StratumConfig<Raw> {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    if let Some(network) = network {
        config.chain = Chain::BitcoinCash;
        config.bitcoin_cash_network = Some(network);
        config.bootstrap_address = example_donation_cashaddr(network).to_string();
    }
    assert_eq!(config.port, None);
    assert_eq!(config.sv2_port, Some(3336));
    config
}

/// Every chain and network a node can run on.
const EVERY_NETWORK: [Option<BitcoinCashNetwork>; 5] = [
    None,
    Some(BitcoinCashNetwork::Mainnet),
    Some(BitcoinCashNetwork::Chipnet),
    Some(BitcoinCashNetwork::Scalenet),
    Some(BitcoinCashNetwork::Regtest),
];

/// Miners connect over Stratum V2 alone, on every chain and network.
#[test]
fn every_network_parses_with_stratum_v2_alone() {
    for network in EVERY_NETWORK {
        let parsed = listener_config(network)
            .parse()
            .unwrap_or_else(|error| panic!("{network:?}: {}", error.message));
        assert_eq!(parsed.port, None, "{network:?}");
        assert_eq!(parsed.sv2_port, Some(3336), "{network:?}");
    }
}

/// A node without a Stratum V2 port could take no work.
#[test]
fn every_network_requires_an_sv2_port() {
    for network in EVERY_NETWORK {
        let mut config = listener_config(network);
        config.sv2_port = None;
        let error = config.parse().unwrap_err();
        assert_eq!(
            error.message, "sv2_port is required: miners connect over Stratum V2",
            "{network:?}"
        );
    }
}

/// A Stratum V1 port is refused on every chain and network, test networks
/// included, and with or without a Stratum V2 port beside it.
#[test]
fn every_network_refuses_a_stratum_v1_port() {
    for network in EVERY_NETWORK {
        for sv2_port in [Some(3336), None] {
            let mut config = listener_config(network);
            config.port = Some(3333);
            config.sv2_port = sv2_port;
            let error = config.parse().unwrap_err();
            assert!(
                error.message.starts_with(
                    "port (Stratum V1) is not supported: miners connect over Stratum V2 only"
                ),
                "{network:?} {sv2_port:?}: {}",
                error.message
            );
            assert!(error.message.contains("Pickaxe"), "{}", error.message);
        }
    }
}

/// Stratum V1 over TLS is still Stratum V1: each of its three settings is
/// refused alone, on every chain and network.
#[test]
fn every_network_refuses_each_stratum_v1_tls_setting() {
    for network in EVERY_NETWORK {
        for setting in ["tls_port", "tls_cert_path", "tls_key_path"] {
            let mut config = listener_config(network);
            match setting {
                "tls_port" => config.tls_port = Some(3334),
                "tls_cert_path" => config.tls_cert_path = Some("/etc/ssl/cert.pem".to_string()),
                _ => config.tls_key_path = Some("/etc/ssl/key.pem".to_string()),
            }
            let error = config.parse().unwrap_err();
            assert!(
                error.message.starts_with(
                    "tls_port, tls_cert_path and tls_key_path (Stratum V1 over TLS) are not supported"
                ),
                "{network:?} {setting}: {}",
                error.message
            );
        }
    }
}

#[test]
fn bitcoin_rejects_a_bitcoin_cash_network() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Mainnet);

    let error = config.parse().unwrap_err();
    assert!(
        error
            .message
            .contains("bitcoin_cash_network is only valid when chain is bitcoin-cash"),
        "unexpected message: {}",
        error.message
    );
}

#[test]
fn bitcoin_cash_regtest_parses_on_the_regtest_network_whatever_network_says() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::BitcoinCash;
    config.sv2_port = Some(3336);
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Regtest);
    config.network = Network::Signet;
    config.bootstrap_address = "bchreg:qqzldt8u5mafprrw6uljppyqg30uhl97ey890dqm34".to_string();
    assert_eq!(config.effective_network(), Network::Regtest);
    assert_eq!(config.parse().unwrap().network, Network::Regtest);
}

#[test]
fn bitcoin_cash_mainnet_uses_the_bitcoin_network() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::BitcoinCash;
    config.sv2_port = Some(3336);
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Mainnet);
    config.network = Network::Signet;
    assert_eq!(config.effective_network(), Network::Bitcoin);
}

#[test]
fn bitcoin_cash_chipnet_uses_the_testnet_network() {
    let mut config = StratumConfig::<Raw>::new_for_test_default();
    config.chain = Chain::BitcoinCash;
    config.sv2_port = Some(3336);
    config.bitcoin_cash_network = Some(BitcoinCashNetwork::Chipnet);
    config.network = Network::Signet;
    assert_eq!(config.effective_network(), Network::Testnet);
}

#[test]
fn bitcoin_keeps_its_configured_network() {
    let config = StratumConfig::<Raw>::new_for_test_default();
    assert_eq!(config.effective_network(), Network::Signet);
}

#[test]
fn load_rejects_zero_api_port() {
    with_var("P2POOL_API__PORT", Some("0"), || {
        let error = Config::load("../config.sample.toml").unwrap_err();
        assert_eq!(error.to_string(), "api.port must be non-zero");
    });
}

#[test]
fn load_rejects_zero_max_requests_per_second() {
    with_var("P2POOL_NETWORK__MAX_REQUESTS_PER_SECOND", Some("0"), || {
        let error = Config::load("../config.sample.toml").unwrap_err();
        assert_eq!(
            error.to_string(),
            "network.max_requests_per_second must be non-zero"
        );
    });
}

#[test]
fn load_accepts_one_max_request_per_second() {
    with_var("P2POOL_NETWORK__MAX_REQUESTS_PER_SECOND", Some("1"), || {
        let config = Config::load("../config.sample.toml").unwrap();
        assert_eq!(config.network.max_requests_per_second, 1);
    });
}

/// A node that sets none of the Stratum V1 over TLS settings parses.
#[test]
fn tls_listener_absent_parses_as_before() {
    let config = StratumConfig::<Raw>::new_for_test_default();
    assert!(config.tls_port.is_none());
    assert!(config.tls_cert_path.is_none());
    assert!(config.tls_key_path.is_none());

    let parsed = config.parse().unwrap();

    assert!(parsed.tls_port.is_none());
    assert!(parsed.tls_cert_path.is_none());
    assert!(parsed.tls_key_path.is_none());
}

#[test]
fn validate_accepts_sample_stratum_difficulties() {
    let config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();

    assert!(config.validate_stratum_difficulties().is_ok());
}

#[test]
fn validate_rejects_zero_start_difficulty() {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.start_difficulty = 0;

    let error = config.validate_stratum_difficulties().unwrap_err();

    assert_eq!(
        error.to_string(),
        "stratum.start_difficulty must be non-zero"
    );
}

#[test]
fn load_rejects_zero_start_difficulty_in_file() {
    let sample = include_str!("../../config.sample.toml")
        .replace("start_difficulty = 1000\n", "start_difficulty = 0\n");
    let mut file = Builder::new().suffix(".toml").tempfile().unwrap();
    file.write_all(sample.as_bytes()).unwrap();

    let error = Config::load(file.path().to_str().unwrap()).unwrap_err();

    assert_eq!(
        error.to_string(),
        "stratum.start_difficulty must be non-zero"
    );
}

#[test]
fn validate_rejects_zero_minimum_difficulty() {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.minimum_difficulty = 0;

    let error = config.validate_stratum_difficulties().unwrap_err();

    assert_eq!(
        error.to_string(),
        "stratum.minimum_difficulty must be non-zero"
    );
}

#[test]
fn validate_rejects_zero_maximum_difficulty() {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.maximum_difficulty = Some(0);

    let error = config.validate_stratum_difficulties().unwrap_err();

    assert_eq!(
        error.to_string(),
        "stratum.maximum_difficulty must be non-zero"
    );
}

#[test]
fn validate_accepts_equal_minimum_and_maximum_difficulty() {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.start_difficulty = 100;
    config.stratum.minimum_difficulty = 100;
    config.stratum.maximum_difficulty = Some(100);

    assert!(config.validate_stratum_difficulties().is_ok());
}

#[test]
fn validate_rejects_start_difficulty_above_maximum() {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.start_difficulty = 10000;
    config.stratum.minimum_difficulty = 100;
    config.stratum.maximum_difficulty = Some(5000);

    let error = config.validate_stratum_difficulties().unwrap_err();

    assert_eq!(
        error.to_string(),
        "stratum.start_difficulty must not be above stratum.maximum_difficulty"
    );
}

#[test]
fn validate_rejects_start_difficulty_below_minimum() {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.start_difficulty = 50;
    config.stratum.minimum_difficulty = 100;

    let error = config.validate_stratum_difficulties().unwrap_err();

    assert_eq!(
        error.to_string(),
        "stratum.start_difficulty must not be below stratum.minimum_difficulty"
    );
}

#[test]
fn validate_accepts_start_difficulty_equal_to_minimum_and_maximum_bounds() {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.minimum_difficulty = 100;
    config.stratum.maximum_difficulty = Some(5000);

    config.stratum.start_difficulty = 100;
    assert!(config.validate_stratum_difficulties().is_ok());

    config.stratum.start_difficulty = 5000;
    assert!(config.validate_stratum_difficulties().is_ok());
}

#[test]
fn validate_accepts_start_difficulty_above_minimum_without_maximum() {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.start_difficulty = 1_000_000_000;
    config.stratum.minimum_difficulty = 100;
    config.stratum.maximum_difficulty = None;

    assert!(config.validate_stratum_difficulties().is_ok());
}

#[test]
fn validate_rejects_minimum_difficulty_above_maximum() {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.minimum_difficulty = 100;
    config.stratum.maximum_difficulty = Some(50);

    let error = config.validate_stratum_difficulties().unwrap_err();

    assert_eq!(
        error.to_string(),
        "stratum.minimum_difficulty must not be above stratum.maximum_difficulty"
    );
}

/// The sample config with the stratum difficulties set, parsed but not
/// validated, for the difficulty boundary tests below.
fn sample_with_difficulties(start: u64, minimum: u64, maximum: Option<u64>) -> Config {
    let mut config: Config = config::Config::builder()
        .add_source(config::File::with_name("../config.sample.toml"))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.stratum.start_difficulty = start;
    config.stratum.minimum_difficulty = minimum;
    config.stratum.maximum_difficulty = maximum;
    config
}

fn difficulty_error(config: &Config) -> String {
    config
        .validate_stratum_difficulties()
        .unwrap_err()
        .to_string()
}

/// One either side of each bound: a start one below the minimum or one
/// above the maximum is refused, and so is a minimum one above the maximum.
#[test]
fn stratum_difficulty_bounds_are_checked_one_either_side() {
    assert!(
        sample_with_difficulties(100, 100, Some(5000))
            .validate_stratum_difficulties()
            .is_ok()
    );
    assert_eq!(
        difficulty_error(&sample_with_difficulties(99, 100, Some(5000))),
        "stratum.start_difficulty must not be below stratum.minimum_difficulty"
    );
    assert!(
        sample_with_difficulties(5000, 100, Some(5000))
            .validate_stratum_difficulties()
            .is_ok()
    );
    assert_eq!(
        difficulty_error(&sample_with_difficulties(5001, 100, Some(5000))),
        "stratum.start_difficulty must not be above stratum.maximum_difficulty"
    );
    assert_eq!(
        difficulty_error(&sample_with_difficulties(5001, 5001, Some(5000))),
        "stratum.minimum_difficulty must not be above stratum.maximum_difficulty"
    );
    assert!(
        sample_with_difficulties(1, 1, Some(1))
            .validate_stratum_difficulties()
            .is_ok()
    );
}

/// An unset maximum is the cap parsing fills in, 2^32, so a start or a
/// minimum above it is refused like one above a configured maximum.
#[test]
fn an_unset_maximum_difficulty_bounds_at_the_default_maximum() {
    assert!(
        sample_with_difficulties(DEFAULT_MAXIMUM_DIFFICULTY, 1, None)
            .validate_stratum_difficulties()
            .is_ok()
    );
    assert_eq!(
        difficulty_error(&sample_with_difficulties(
            DEFAULT_MAXIMUM_DIFFICULTY + 1,
            1,
            None
        )),
        "stratum.start_difficulty must not be above the default \
         stratum.maximum_difficulty, 4294967296"
    );
    assert!(
        sample_with_difficulties(DEFAULT_MAXIMUM_DIFFICULTY, DEFAULT_MAXIMUM_DIFFICULTY, None)
            .validate_stratum_difficulties()
            .is_ok()
    );
    assert_eq!(
        difficulty_error(&sample_with_difficulties(
            DEFAULT_MAXIMUM_DIFFICULTY + 1,
            DEFAULT_MAXIMUM_DIFFICULTY + 1,
            None
        )),
        "stratum.minimum_difficulty must not be above the default \
         stratum.maximum_difficulty, 4294967296"
    );
}

fn sample_api_config(
    auth_user: Option<&str>,
    auth_token: Option<&str>,
    auth_password: Option<&str>,
) -> ApiConfig {
    ApiConfig {
        hostname: "127.0.0.1".to_string(),
        port: 46884,
        auth_user: auth_user.map(str::to_string),
        auth_token: auth_token.map(str::to_string),
        auth_password: auth_password.map(str::to_string),
        cors_allowed: false,
        public_dashboard: false,
        web_root: None,
    }
}

#[test]
fn api_auth_allows_both_absent() {
    let api = sample_api_config(None, None, None);
    assert!(api.validate_server_auth().is_ok());
    assert!(api.validate_auth(false).is_ok());
}

#[test]
fn api_auth_allows_valid_user_and_token() {
    let api = sample_api_config(Some("admin"), Some("salt$hmac"), None);
    assert!(api.validate_server_auth().is_ok());
    assert!(api.validate_auth(false).is_ok());
}

#[test]
fn api_auth_refuses_user_without_token() {
    let api = sample_api_config(Some("admin"), None, None);
    assert!(
        api.validate_server_auth()
            .unwrap_err()
            .contains("auth_user is set without auth_token")
    );
    assert!(
        api.validate_auth(false)
            .unwrap_err()
            .contains("auth_user is set without auth_token")
    );
}

#[test]
fn api_auth_allows_client_password_at_load_but_refuses_at_server_start() {
    let api = sample_api_config(Some("admin"), None, Some("pw"));
    assert!(api.validate_auth(false).is_ok());
    let err = api.validate_server_auth().unwrap_err();
    assert!(err.contains("auth_password"), "{err}");
    assert!(err.contains("auth_token"), "{err}");
}

#[test]
fn api_auth_refuses_token_without_user() {
    let api = sample_api_config(None, Some("salt$hmac"), None);
    assert!(
        api.validate_server_auth()
            .unwrap_err()
            .contains("auth_token is set without auth_user")
    );
    assert!(
        api.validate_auth(false)
            .unwrap_err()
            .contains("auth_token is set without auth_user")
    );
}

#[test]
fn api_auth_refuses_empty_user() {
    let api = sample_api_config(Some(""), Some("salt$hmac"), None);
    assert!(
        api.validate_server_auth()
            .unwrap_err()
            .contains("auth_user must not be empty")
    );
}

#[test]
fn api_auth_refuses_empty_token() {
    let api = sample_api_config(Some("admin"), Some(""), None);
    assert!(
        api.validate_server_auth()
            .unwrap_err()
            .contains("auth_token must not be empty")
    );
}

#[test]
fn api_auth_refuses_malformed_token_without_separator() {
    let api = sample_api_config(Some("admin"), Some("not-a-token"), None);
    assert!(
        api.validate_server_auth()
            .unwrap_err()
            .contains("salt$hmac")
    );
}

#[test]
fn api_auth_refuses_malformed_token_with_empty_side() {
    let left_empty = sample_api_config(Some("admin"), Some("$hmac"), None);
    assert!(
        left_empty
            .validate_server_auth()
            .unwrap_err()
            .contains("salt$hmac")
    );
    let right_empty = sample_api_config(Some("admin"), Some("salt$"), None);
    assert!(
        right_empty
            .validate_server_auth()
            .unwrap_err()
            .contains("salt$hmac")
    );
    let extra_sep = sample_api_config(Some("admin"), Some("a$b$c"), None);
    assert!(
        extra_sep
            .validate_server_auth()
            .unwrap_err()
            .contains("salt$hmac")
    );
}

#[test]
fn config_load_refuses_half_configured_api_auth() {
    with_var("P2POOL_API__AUTH_USER", Some("admin"), || {
        let error = Config::load("../config.sample.toml").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("auth_user is set without auth_token"),
            "{error}"
        );
    });
    with_var("P2POOL_API__AUTH_TOKEN", Some("salt$hmac"), || {
        let error = Config::load("../config.sample.toml").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("auth_token is set without auth_user"),
            "{error}"
        );
    });
}

/// The sample config with `freedom_names_dns` set to `server`.
fn load_with_freedom_names_dns(server: &str) -> Result<Config, config::ConfigError> {
    with_var("P2POOL_NETWORK__FREEDOM_NAMES_DNS", Some(server), || {
        Config::load("../config.sample.toml")
    })
}

#[test]
fn freedom_names_dns_is_an_ip_and_port() {
    for server in ["127.0.0.1:8053", "[::1]:8053"] {
        let network = load_with_freedom_names_dns(server).unwrap().network;
        assert_eq!(network.freedom_names_server(), server.parse().ok());
    }
    for server in ["127.0.0.1:0", "127.0.0.1", "localhost:8053", ""] {
        let error = load_with_freedom_names_dns(server).unwrap_err().to_string();
        assert!(error.contains("freedom_names_dns"), "{server}: {error}");
    }
}

/// A node whose connections all go through Tor asks no DNS server itself.
#[test]
fn freedom_names_dns_is_not_asked_with_proxy_clearnet() {
    let mut network = NetworkConfig {
        freedom_names_dns: Some("127.0.0.1:8053".to_string()),
        ..NetworkConfig::default()
    };
    assert!(network.freedom_names_server().is_some());
    network.proxy_clearnet = true;
    assert_eq!(network.freedom_names_server(), None);
}

#[test]
fn network_trusted_share_matches_release_constants() {
    assert_eq!(BitcoinCashNetwork::Mainnet.trusted_share().unwrap(), None);
    let chipnet = BitcoinCashNetwork::Chipnet
        .trusted_share()
        .unwrap()
        .unwrap();
    assert_eq!(chipnet.height, 73_044);
    assert_eq!(
        chipnet.hash.to_string(),
        "5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff"
    );
    assert_eq!(chipnet.source, TrustedShareSource::BuiltIn);
    assert_eq!(chipnet.time, Some(1_798_284_596));
    assert_eq!(BitcoinCashNetwork::Scalenet.trusted_share().unwrap(), None);
    assert_eq!(BitcoinCashNetwork::Regtest.trusted_share().unwrap(), None);

    let zero_height = BuiltInTrustedShare {
        height: 0,
        hash: "5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff",
        time: 1_798_284_596,
    };
    assert!(zero_height.try_to_trusted_share().is_err());

    let bad_hash = BuiltInTrustedShare {
        height: 10,
        hash: "nothex",
        time: 1_798_284_596,
    };
    assert!(bad_hash.try_to_trusted_share().is_err());
}

#[test]
fn trusted_share_parse_accepts_valid_and_rejects_malformed() {
    let hash = "5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff";
    let parsed = TrustedShare::parse(&format!("123456:{hash}")).unwrap();
    assert_eq!(parsed.height, 123_456);
    assert_eq!(parsed.hash.to_string(), hash);
    assert_eq!(parsed.source, TrustedShareSource::Config);
    assert_eq!(parsed.time, None);
    assert_eq!(parsed.to_string(), format!("123456:{hash}"));

    assert!(TrustedShare::parse(&format!("0:{hash}")).is_err());
    assert!(TrustedShare::parse(&format!("+10:{hash}")).is_err());
    assert!(TrustedShare::parse(&format!("-1:{hash}")).is_err());
    assert!(TrustedShare::parse(&format!(" 10:{hash}")).is_err());
    assert!(TrustedShare::parse(hash).is_err());
    assert!(TrustedShare::parse("10:nothex").is_err());
    assert!(TrustedShare::parse("10:abcd").is_err());
    assert!(TrustedShare::parse(&format!("10:{hash}:extra")).is_err());
}

#[test]
fn resolve_trusted_shares_merges_deduplicates_and_rejects_conflicts() {
    let other_hash = "00000000000000000000000000000000000000000000000000000000000000aa";
    let chipnet_hash = "5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff";

    let built_in_only =
        resolve_trusted_shares(Chain::BitcoinCash, Some(BitcoinCashNetwork::Chipnet), None)
            .unwrap();
    assert_eq!(built_in_only.len(), 1);
    assert_eq!(built_in_only[0].height, 73_044);

    let config_only = resolve_trusted_shares(
        Chain::BitcoinCash,
        Some(BitcoinCashNetwork::Regtest),
        Some(&format!("500:{other_hash}")),
    )
    .unwrap();
    assert_eq!(config_only.len(), 1);
    assert_eq!(config_only[0].height, 500);
    assert_eq!(config_only[0].source, TrustedShareSource::Config);

    let both = resolve_trusted_shares(
        Chain::BitcoinCash,
        Some(BitcoinCashNetwork::Chipnet),
        Some(&format!("500:{other_hash}")),
    )
    .unwrap();
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].height, 500);
    assert_eq!(both[1].height, 73_044);

    let same = resolve_trusted_shares(
        Chain::BitcoinCash,
        Some(BitcoinCashNetwork::Chipnet),
        Some(&format!("73044:{chipnet_hash}")),
    )
    .unwrap();
    assert_eq!(same.len(), 1);
    assert_eq!(same[0].source, TrustedShareSource::BuiltIn);
    assert_eq!(same[0].time, Some(1_798_284_596));

    let conflict = resolve_trusted_shares(
        Chain::BitcoinCash,
        Some(BitcoinCashNetwork::Chipnet),
        Some(&format!("73044:{other_hash}")),
    );
    assert!(conflict.is_err());
    assert!(conflict.unwrap_err().message.contains("73044"));

    let bitcoin_config =
        resolve_trusted_shares(Chain::Bitcoin, None, Some(&format!("500:{other_hash}"))).unwrap();
    assert_eq!(bitcoin_config.len(), 1);
    assert_eq!(bitcoin_config[0].height, 500);
}

#[test]
fn release_trusted_share_freshness_respects_boundaries() {
    let now = 1_800_000_000u64;
    assert!(is_trusted_share_fresh_for_release(
        now - RELEASE_TRUSTED_SHARE_MAX_AGE_SECS,
        now
    ));
    assert!(!is_trusted_share_fresh_for_release(
        now - RELEASE_TRUSTED_SHARE_MAX_AGE_SECS - 1,
        now
    ));
    assert!(is_trusted_share_fresh_for_release(now + 7_200, now));
    assert!(!is_trusted_share_fresh_for_release(now + 7_201, now));
}

#[test]
fn config_load_validates_trusted_share() {
    let valid = "123456:5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff";
    let loaded = with_var("P2POOL_NETWORK__TRUSTED_SHARE", Some(valid), || {
        Config::load("../config.sample.toml")
    })
    .unwrap();
    assert_eq!(loaded.trusted_shares().unwrap().len(), 2);

    let bad_zero = with_var(
        "P2POOL_NETWORK__TRUSTED_SHARE",
        Some("0:5129d1c56ca9a3364d829a6f6dc9596beef894c0b79ae4077ece6b09cdd704ff"),
        || Config::load("../config.sample.toml"),
    );
    assert!(bad_zero.unwrap_err().to_string().contains("trusted_share"));

    let bad_syntax = with_var("P2POOL_NETWORK__TRUSTED_SHARE", Some("not-a-share"), || {
        Config::load("../config.sample.toml")
    });
    assert!(
        bad_syntax
            .unwrap_err()
            .to_string()
            .contains("trusted_share")
    );
}
