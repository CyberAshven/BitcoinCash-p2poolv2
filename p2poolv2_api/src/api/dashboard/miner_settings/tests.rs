// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

const WALLET: &str = "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hr";
const WALLET_WITH_TOKENS: &str = "bchtest:zr7fzmep8g7h7ymfxy74lgc0v950j3r295x8qj2hgs";
const SCRIPT: &str = "bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t";
/// The share address of [`WALLET`], as `p2poolv2_cli bch-share-address`
/// prints it.
const SHARE_OF_WALLET: &str = "tp2pool:qr7fzmep8g7h7ymfxy74lgc0v950j3r295mz06fluu";
const MAINNET_WALLET: &str = "bitcoincash:qr6m7j9njldwwzlg9v7v53unlr4jkmx6eylep8ekg2";

fn chipnet_instance() -> Instance {
    Instance {
        network: BitcoinCashNetwork::Chipnet,
        host: "pool.example".to_string(),
        sv2_port: "3338".to_string(),
        authority_key: Some("9aw8key".to_string()),
        owns_the_shares: false,
        takes_coinbase_only: true,
    }
}

/// The text of `answer`'s block number `index`, a command or a config file.
fn text(answer: &Settings, index: usize) -> &str {
    let Body::Text(text) = &answer.blocks[index].body else {
        panic!("block {index} has fields");
    };
    text
}

/// The fields of `answer`'s block number `index`, a device.
fn fields(answer: &Settings, index: usize) -> Vec<(&str, &str)> {
    let Body::Fields(fields) = &answer.blocks[index].body else {
        panic!("block {index} is a text");
    };
    fields
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect()
}

#[test]
fn a_direct_miner_gets_the_url_with_the_pinned_key_and_its_identity() {
    let choices = Choices {
        payout: SCRIPT.to_string(),
        share_owner: WALLET.to_string(),
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert_eq!(answer.problems, Vec::<Problem>::new());
    assert_eq!(answer.path, ["SV2 miner", "this public P2Pool instance"]);
    assert_eq!(answer.share_address.as_deref(), Some(SHARE_OF_WALLET));
    assert_eq!(answer.payout_address.as_deref(), Some(SCRIPT));
    assert_eq!(answer.blocks.len(), 1);
    assert_eq!(
        fields(&answer, 0),
        [
            ("URL", "stratum2+tcp://pool.example:3338/9aw8key"),
            ("Host", "pool.example"),
            ("Port", "3338"),
            ("Key", "9aw8key"),
            ("User", &format!("{SCRIPT}.rig1,p2p={SHARE_OF_WALLET}")),
        ]
    );
}

/// A node with a `miner_address` refuses a miner that names another owner
/// (`resolve_cash_share`), so its settings name none.
#[test]
fn a_node_that_owns_the_shares_gets_a_user_without_an_owner() {
    let node = Instance {
        owns_the_shares: true,
        ..chipnet_instance()
    };
    let choices = Choices {
        payout: WALLET.to_string(),
        share_owner: "left over from another node".to_string(),
        ..Choices::default()
    };

    let answer = settings(&choices, &node);

    assert_eq!(answer.problems, Vec::<Problem>::new());
    assert_eq!(answer.share_address, None);
    let user = format!("{WALLET}.rig1");
    assert_eq!(fields(&answer, 0).last(), Some(&("User", user.as_str())));
    assert!(!answer.notes.contains(&NO_SHARE_OWNER_NOTE.to_string()));
}

/// A node with `sv2_coinbase_only = false` refuses the connection of a miner
/// that asks for that mode, which is the form's default.
#[test]
fn a_node_that_refuses_coinbase_only_is_never_asked_for_it() {
    let node = Instance {
        takes_coinbase_only: false,
        ..chipnet_instance()
    };
    let through_knuth = Choices {
        templates: Templates::Knuth,
        ..Choices::default()
    };
    let through_pickaxe = Choices {
        templates: Templates::OtherNode,
        ..Choices::default()
    };

    let knuth = settings(&through_knuth, &node);
    let pickaxe = settings(&through_pickaxe, &node);

    assert!(text(&knuth, 0).ends_with("= full-template"));
    assert!(knuth.notes.contains(&FULL_TEMPLATE_NOTE.to_string()));
    assert!(text(&pickaxe, 0).ends_with(" --job-declaration full"));
}

#[test]
fn a_token_aware_payout_is_shown_in_its_plain_form_with_a_word_about_it() {
    let token_aware = Choices {
        payout: WALLET_WITH_TOKENS.to_string(),
        ..Choices::default()
    };
    let without_prefix_in_capitals = Choices {
        payout: "QR7FZMEP8G7H7YMFXY74LGC0V950J3R295PDNVY3HR".to_string(),
        ..Choices::default()
    };

    let changed = settings(&token_aware, &chipnet_instance());
    let kept = settings(&without_prefix_in_capitals, &chipnet_instance());

    let user = format!("{WALLET}.rig1,p2p=<share address>");
    assert_eq!(fields(&changed, 0).last(), Some(&("User", user.as_str())));
    assert_eq!(fields(&kept, 0).last(), Some(&("User", user.as_str())));
    assert!(changed.notes.contains(&TOKEN_AWARE_NOTE.to_string()));
    assert!(!kept.notes.contains(&TOKEN_AWARE_NOTE.to_string()));
}

/// The payout address owns the shares only when the miner says so.
#[test]
fn the_share_owner_is_never_filled_in_from_the_payout() {
    let choices = Choices {
        payout: WALLET.to_string(),
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert_eq!(answer.share_address, None);
    let user = format!("{WALLET}.rig1,p2p=<share address>");
    assert_eq!(fields(&answer, 0).last(), Some(&("User", user.as_str())));
    assert!(answer.notes.contains(&NO_SHARE_OWNER_NOTE.to_string()));
}

#[test]
fn one_key_for_payout_and_shares_is_pointed_out() {
    let choices = Choices {
        payout: WALLET.to_string(),
        share_owner: WALLET_WITH_TOKENS.to_string(),
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert!(answer.notes.contains(&ONE_KEY_NOTE.to_string()));
}

#[test]
fn an_sv1_miner_goes_through_pickaxe() {
    let choices = Choices {
        device: Device::Sv1,
        pickaxe_host: "192.168.1.20".to_string(),
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert_eq!(
        answer.path,
        ["SV1 miner", "Pickaxe", "this public P2Pool instance"]
    );
    assert_eq!(
        text(&answer, 0),
        "pickaxe stratum-v2 serve --chipnet --sv1-listen 192.168.1.20:3333 \
         --upstream pool.example:3338 --upstream-key 9aw8key --upstream-user <payout address>.rig1,p2p=<share address>"
    );
    assert_eq!(
        fields(&answer, 1),
        [
            ("URL", "stratum+tcp://192.168.1.20:3333"),
            ("User", "<payout address>.rig1"),
            ("Password", "x"),
        ]
    );
}

/// Pickaxe is on mainnet unless it is told otherwise.
#[test]
fn pickaxe_needs_no_network_on_mainnet() {
    let choices = Choices {
        device: Device::Sv1,
        ..Choices::default()
    };
    let instance = Instance {
        network: BitcoinCashNetwork::Mainnet,
        ..chipnet_instance()
    };

    let answer = settings(&choices, &instance);

    assert_eq!(
        text(&answer, 0),
        "pickaxe stratum-v2 serve --sv1-listen 0.0.0.0:3333 --upstream pool.example:3338 \
         --upstream-key 9aw8key --upstream-user <payout address>.rig1,p2p=<share address>"
    );
}

/// Nobody is sent off with a command for another network without a word.
#[test]
fn a_network_pickaxe_does_not_know_is_pointed_out() {
    let through_pickaxe = Choices {
        device: Device::Sv1,
        ..Choices::default()
    };
    let notes_on = |network, choices: &Choices| {
        let instance = Instance {
            network,
            ..chipnet_instance()
        };
        settings(choices, &instance).notes.join(" ")
    };

    for network in [BitcoinCashNetwork::Regtest, BitcoinCashNetwork::Scalenet] {
        let note = format!("instance is on {}:", network.name());
        assert!(notes_on(network, &through_pickaxe).contains(&note));
        assert!(!notes_on(network, &Choices::default()).contains(&note));
    }
    for network in [BitcoinCashNetwork::Mainnet, BitcoinCashNetwork::Chipnet] {
        assert!(!notes_on(network, &through_pickaxe).contains("knows mainnet and chipnet only"));
    }
}

/// Knuth declares the jobs, so its own devices name only the worker.
#[test]
fn an_sv2_miner_on_knuth_goes_straight_to_it() {
    let choices = Choices {
        templates: Templates::Knuth,
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert_eq!(
        text(&answer, 0),
        "sv2.enabled                        = true\n\
         sv2.bind                           = 0.0.0.0\n\
         sv2.port                           = 8442\n\
         sv2.noise                          = true\n\
         sv2.mining.enabled                 = true\n\
         sv2.mining.address                 = <payout address>\n\
         sv2.jd.enabled                     = true\n\
         sv2.jd.mining_address              = pool.example:3338\n\
         sv2.jd.mining_authority_public_key = 9aw8key\n\
         sv2.jd.jds_address                 = pool.example:3338\n\
         sv2.jd.jds_authority_public_key    = 9aw8key\n\
         sv2.jd.user_identity               = <payout address>.rig1,p2p=<share address>\n\
         sv2.jd.mode                        = coinbase-only"
    );
    assert_eq!(
        fields(&answer, 1),
        [
            (
                "URL",
                "stratum2+tcp://<Knuth computer's LAN address>:8442/<Knuth key>"
            ),
            ("User", "rig1"),
        ]
    );
    assert!(answer.notes.contains(&COINBASE_ONLY_NOTE.to_string()));
}

#[test]
fn an_sv2_miner_on_knuth_may_go_through_pickaxe() {
    let choices = Choices {
        templates: Templates::Knuth,
        via_pickaxe: true,
        knuth_host: "192.168.1.30".to_string(),
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert_eq!(answer.blocks.len(), 3);
    assert!(text(&answer, 0).contains("= 192.168.1.30\n"));
    assert_eq!(
        text(&answer, 1),
        "pickaxe stratum-v2 serve --chipnet --listen 0.0.0.0:3336 \
         --upstream 192.168.1.30:8442 --upstream-key <Knuth key> --upstream-user rig1"
    );
    assert_eq!(
        fields(&answer, 2),
        [
            (
                "URL",
                "stratum2+tcp://<Pickaxe computer's LAN address>:3336/<Pickaxe key>"
            ),
            ("User", "rig1"),
        ]
    );
}

/// Pickaxe and Knuth read an address where they listen, and nothing else. The
/// devices and Pickaxe find each computer by its name.
#[test]
fn a_computer_given_by_its_name_listens_at_every_address() {
    let choices = Choices {
        device: Device::Sv1,
        templates: Templates::Knuth,
        pickaxe_host: "pickaxe.lan".to_string(),
        knuth_host: "knuth.lan".to_string(),
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert_eq!(answer.problems, Vec::<Problem>::new());
    assert!(text(&answer, 0).contains("sv2.bind                           = 0.0.0.0\n"));
    assert!(text(&answer, 1).contains("--sv1-listen 0.0.0.0:3333 --upstream knuth.lan:8442 "));
    assert_eq!(
        fields(&answer, 2)[0],
        ("URL", "stratum+tcp://pickaxe.lan:3333")
    );
}

/// Behind Pickaxe on the same computer, Knuth listens to that computer only.
#[test]
fn an_sv1_miner_reaches_knuth_through_pickaxe() {
    let choices = Choices {
        device: Device::Sv1,
        templates: Templates::Knuth,
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert_eq!(
        answer.path,
        [
            "SV1 miner",
            "Pickaxe",
            "your Knuth",
            "this public P2Pool instance (Job Declaration)"
        ]
    );
    assert!(text(&answer, 0).contains("sv2.bind                           = 127.0.0.1\n"));
    assert_eq!(
        text(&answer, 1),
        "pickaxe stratum-v2 serve --chipnet --sv1-listen 0.0.0.0:3333 \
         --upstream 127.0.0.1:8442 --upstream-key <Knuth key> --upstream-user rig1"
    );
    assert_eq!(
        fields(&answer, 2),
        [
            ("URL", "stratum+tcp://<Pickaxe computer's LAN address>:3333"),
            ("User", "rig1"),
            ("Password", "x"),
        ]
    );
}

#[test]
fn pickaxe_declares_the_jobs_for_a_bchn_or_bchd() {
    let choices = Choices {
        templates: Templates::OtherNode,
        jd_mode: JdMode::FullTemplate,
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert!(text(&answer, 0).ends_with(" --job-declaration full"));
    assert!(answer.notes.contains(&PICKAXE_NODE_NOTE.to_string()));
    assert!(answer.notes.contains(&FULL_TEMPLATE_NOTE.to_string()));
}

/// Pickaxe, Knuth's Job Declaration and a Bitaxe connect only to a node with
/// a key.
#[test]
fn an_instance_without_a_key_is_named_as_the_problem() {
    let keyless = Instance {
        authority_key: None,
        ..chipnet_instance()
    };
    let through_pickaxe = Choices {
        device: Device::Sv1,
        ..Choices::default()
    };

    let direct = settings(&Choices::default(), &keyless);
    let translated = settings(&through_pickaxe, &keyless);

    assert_eq!(
        fields(&direct, 0)[0],
        ("URL", "stratum2+tcp://pool.example:3338")
    );
    assert!(fields(&direct, 0).iter().all(|(name, _)| *name != "Key"));
    let [no_key] = &direct.problems[..] else {
        panic!("{:?}", direct.problems);
    };
    assert_eq!(no_key.field, None);
    assert!(
        no_key
            .text
            .contains("a Bitaxe connects only to an instance that has one")
    );
    assert!(no_key.text.ends_with("over a network you trust."));
    let [no_key] = &translated.problems[..] else {
        panic!("{:?}", translated.problems);
    };
    assert!(
        no_key
            .text
            .contains("Pickaxe connects only to an instance that has one")
    );
    assert!(no_key.text.ends_with("ask its operator to set one."));
}

#[test]
fn a_payout_left_empty_is_pointed_out() {
    let typed = Choices {
        payout: WALLET.to_string(),
        ..Choices::default()
    };

    let empty = settings(&Choices::default(), &chipnet_instance());
    let filled = settings(&typed, &chipnet_instance());

    assert_eq!(empty.notes[0], NO_PAYOUT_NOTE);
    assert_eq!(empty.problems, Vec::<Problem>::new());
    assert!(!filled.notes.contains(&NO_PAYOUT_NOTE.to_string()));
}

#[test]
fn an_address_only_this_computer_reaches_is_pointed_out() {
    let opened_at_home = Instance {
        host: "127.0.0.1".to_string(),
        ..chipnet_instance()
    };

    let local = settings(&Choices::default(), &opened_at_home);
    let reachable = settings(&Choices::default(), &chipnet_instance());

    assert!(local.notes.contains(&LOCAL_HOST_NOTE.to_string()));
    assert!(!reachable.notes.contains(&LOCAL_HOST_NOTE.to_string()));
}

#[test]
fn what_is_typed_wrong_is_named_and_left_out() {
    let choices = Choices {
        payout: "bchtest:qr7fzmep8g7h7ymfxy74lgc0v950j3r295pdnvy3hq".to_string(),
        share_owner: SCRIPT.to_string(),
        worker: "rig 1".to_string(),
        device: Device::Sv1,
        pickaxe_host: "192.168.1.20:3333".to_string(),
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    let [payout, share_owner, worker, pickaxe_host] = &answer.problems[..] else {
        panic!("{:?}", answer.problems);
    };
    assert_eq!(payout.field, Some("payout"));
    assert!(payout.text.contains("a character is mistyped"));
    assert_eq!(share_owner.field, Some("share_owner"));
    assert_eq!(share_owner.text, ONLY_A_KEY_OWNS_SHARES);
    assert_eq!(worker.field, Some("worker"));
    assert!(worker.text.starts_with("A worker name has only"));
    assert_eq!(pickaxe_host.field, Some("pickaxe_host"));
    assert!(
        pickaxe_host
            .text
            .starts_with("The address of the Pickaxe computer")
    );
    assert!(text(&answer, 0).contains("--sv1-listen 0.0.0.0:3333 "));
    assert!(text(&answer, 0).ends_with("--upstream-user <payout address>,p2p=<share address>"));
}

/// The page hides both fields on this route, so nobody could correct them.
#[test]
fn a_host_the_route_does_not_use_is_no_problem() {
    let choices = Choices {
        pickaxe_host: "$(reboot)".to_string(),
        knuth_host: "not a host".to_string(),
        ..Choices::default()
    };

    let answer = settings(&choices, &chipnet_instance());

    assert_eq!(answer.problems, Vec::<Problem>::new());
}

#[test]
fn a_host_is_a_name_or_an_ipv4_address_without_a_port() {
    assert_eq!(computer("Knuth", " knuth-1.lan "), Ok(Some("knuth-1.lan")));
    assert_eq!(computer("Knuth", "192.168.1.30"), Ok(Some("192.168.1.30")));
    assert_eq!(computer("Knuth", ""), Ok(None));
    assert!(computer("Knuth", "192.168.1.30:8442").is_err());
    assert!(computer("Knuth", "192.168.1").is_err());
    assert!(computer("Knuth", "192.168.1.300").is_err());
    assert!(computer("Knuth", "fe80::1").is_err());
    assert!(computer("Knuth", "$(reboot)").is_err());
    assert!(computer("Knuth", "knuth-1.lan;reboot").is_err());
}

#[test]
fn a_payout_is_read_as_when_the_miner_connects() {
    let network = BitcoinCashNetwork::Chipnet;
    let wallet = payout_address(WALLET, network).unwrap().unwrap();

    //* Without its prefix, in capitals, or as a token-aware address.
    let bare = WALLET.trim_start_matches("bchtest:");
    assert_eq!(payout_address(bare, network), Ok(Some(wallet.clone())));
    assert_eq!(
        payout_address(&bare.to_ascii_uppercase(), network),
        Ok(Some(wallet.clone()))
    );
    assert_eq!(
        payout_address(WALLET_WITH_TOKENS, network),
        Ok(Some(wallet))
    );
    assert_eq!(payout_address("  ", network), Ok(None));

    let problem = payout_address(SHARE_OF_WALLET, network).unwrap_err();
    assert!(problem.starts_with("That is a share address."), "{problem}");
    let problem = payout_address(MAINNET_WALLET, network).unwrap_err();
    assert!(problem.contains("for another network"), "{problem}");
    let problem = payout_address("n4eA2nbYqErp7H6jebchxAN59DmNpksexv", network).unwrap_err();
    assert!(problem.contains("addresses in the old format"), "{problem}");
}

#[test]
fn a_share_owner_may_be_a_wallet_address_or_a_share_address() {
    let network = BitcoinCashNetwork::Chipnet;
    let share = share_address(WALLET, network);

    assert_eq!(
        share.as_ref().unwrap().unwrap().encode(),
        SHARE_OF_WALLET.to_string()
    );
    assert_eq!(share_address(SHARE_OF_WALLET, network), share);
    assert_eq!(share_address(WALLET_WITH_TOKENS, network), share);
    assert_eq!(share_address("", network), Ok(None));
    assert!(share_address(MAINNET_WALLET, network).is_err());
}
