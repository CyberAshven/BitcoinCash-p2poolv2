// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

const NOW: u64 = 1_798_500_000;

/// A mainnet node that has been up for a day and has nothing wrong with it.
fn node_in_order() -> Facts {
    Facts {
        now: NOW,
        started_at: NOW - 86_400,
        stage: NodeStage {
            stage: StartStage::Running,
            since: NOW - 86_000,
            obstacle: None,
        },
        is_bitcoin_cash: true,
        is_regtest: false,
        for_operator: true,
        bitcoin_node: BitcoinNodeState {
            report: Some(BitcoinNodeReport {
                software: Some("BCHN 29.2.1".to_string()),
                initial_block_download: Some(false),
                blocks: Some(930_000),
                headers: Some(930_000),
                verification_progress: Some(1.0),
                connections: Some(8),
                warnings: Vec::new(),
                clock_ahead_secs: Some(1),
            }),
            height_seen_at: Some(NOW - 300),
            alone_since: None,
            failure: None,
        },
        refuses_newer_shares: false,
        running: Some(RunningFacts {
            share_chain: Some(ShareChainFacts {
                height: 12_345,
                grew_at: NOW - 3,
                newest_share_time: (NOW - 4) as u32,
                header_height: 12_345,
                current: true,
                stopped_by_split: false,
            }),
            peers: Some(PeerCounts {
                connected: 8,
                outgoing: 5,
                incoming: 3,
            }),
            mining: MiningFacts {
                port_open: true,
                work_height: Some(930_001),
            },
        }),
    }
}

/// The finding of the check called `name`.
fn finding(status: &NodeStatus, name: &str) -> Finding {
    let check = status.checks.iter().find(|check| check.name == name);
    check.unwrap().finding.clone()
}

#[test]
fn a_node_in_order_has_four_good_checks_and_nothing_to_say() {
    let status = node_in_order().judge();

    assert_eq!(status.level, Level::Good);
    assert_eq!(status.as_of, NOW);
    assert_eq!(status.uptime_secs, 86_400);
    assert_eq!(
        status.checks,
        [
            Check {
                name: "bitcoin_node",
                label: "BCH node",
                finding: Finding::new(Level::Good, "Synced", "BCHN 29.2.1, block 930000, 8 peers"),
            },
            Check {
                name: "share_chain",
                label: "Share chain",
                finding: Finding::new(Level::Good, "Current", "height 12345, 4 s ago"),
            },
            Check {
                name: "peers",
                label: "P2Pool peers",
                finding: Finding::new(Level::Good, "8 connected", "5 out, 3 in"),
            },
            Check {
                name: "mining",
                label: "Mining",
                finding: Finding::new(Level::Good, "Ready", "for block 930001"),
            },
        ]
    );
}

/// What an alarm in Prometheus reads.
#[test]
fn the_metrics_carry_the_level_of_every_check_as_a_number() {
    let mut facts = node_in_order();
    facts.stage.since = NOW - 1;
    facts.running.as_mut().unwrap().peers = Some(PeerCounts {
        connected: 0,
        outgoing: 0,
        incoming: 0,
    });
    facts.bitcoin_node.report.as_mut().unwrap().clock_ahead_secs = Some(-120);

    let exposition = facts.judge().exposition();

    assert!(exposition.contains("# TYPE node_check_level gauge\n"));
    assert!(exposition.contains("node_check_level{check=\"bitcoin_node\"} 0\n"));
    assert!(exposition.contains("node_check_level{check=\"peers\"} 1\n"));
    assert!(exposition.contains("node_check_level{check=\"clock\"} 2\n"));
}

/// The keys other programs read.
#[test]
fn the_json_answer_carries_the_checks_and_the_numbers_behind_them() {
    let answer = serde_json::to_value(node_in_order().judge()).unwrap();

    assert_eq!(answer["level"], "good");
    assert_eq!(answer["stage"], "running");
    assert_eq!(answer["stage_since"], NOW - 86_000);
    assert_eq!(answer["checks"][0]["name"], "bitcoin_node");
    assert_eq!(answer["checks"][0]["level"], "good");
    assert_eq!(answer["checks"][0]["value"], "Synced");
    assert_eq!(answer["bitcoin_node"]["blocks"], 930_000);
    assert!(answer["bitcoin_node"]["unanswered_since"].is_null());
    assert_eq!(answer["share_chain"]["height"], 12_345);
    assert_eq!(answer["peers"]["connected"], 8);
    assert_eq!(answer["mining"]["work_height"], 930_001);
}

/// The first minute of silence is a notice; from then on miners have lost
/// their work, and the reason is said once.
#[test]
fn a_silent_bitcoin_node_becomes_urgent_when_the_work_is_withdrawn() {
    let refused = |since| {
        Some(BitcoinNodeFailure {
            since,
            reason: "connection refused by 10.0.0.7".to_string(),
            kind: FailureKind::Silent,
        })
    };
    let mut facts = node_in_order();
    facts.bitcoin_node.failure = refused(NOW - 59);
    let status = facts.judge();
    assert_eq!(finding(&status, "bitcoin_node").level, Level::Notice);

    let mut facts = node_in_order();
    facts.bitcoin_node.failure = refused(NOW - 60);
    facts.running.as_mut().unwrap().mining.work_height = None;
    let status = facts.judge();
    let bitcoin_node = finding(&status, "bitcoin_node");
    assert_eq!(bitcoin_node.level, Level::Urgent);
    assert_eq!(bitcoin_node.detail, "for 1 min");
    let message = bitcoin_node.message.unwrap();
    assert!(message.contains("Miners get no work until it answers."));
    assert!(message.contains("connection refused by 10.0.0.7"));
    let mining = finding(&status, "mining");
    assert_eq!(mining.level, Level::Urgent);
    assert_eq!(mining.message, None);
}

/// What the Bitcoin Cash node says in its own words can name addresses.
#[test]
fn a_visitor_does_not_read_the_words_of_the_bitcoin_node() {
    let mut facts = node_in_order();
    facts.for_operator = false;
    facts.bitcoin_node.failure = Some(BitcoinNodeFailure {
        since: NOW - 60,
        reason: "connection refused by 10.0.0.7".to_string(),
        kind: FailureKind::Silent,
    });
    let answer = serde_json::to_string(&facts.judge()).unwrap();
    assert!(!answer.contains("10.0.0.7"));

    let mut facts = node_in_order();
    facts.for_operator = false;
    facts.bitcoin_node.report.as_mut().unwrap().warnings = vec!["Disk space is low".to_string()];
    let status = facts.judge();
    assert_eq!(status.level, Level::Notice);
    assert!(
        !serde_json::to_string(&status)
            .unwrap()
            .contains("Disk space")
    );

    let mut facts = node_in_order();
    facts.for_operator = false;
    facts.stage.obstacle = Some("The node in [bitcoinrpc] is on chain \"main\".".to_string());
    let status = facts.judge();
    assert_eq!(
        finding(&status, "bitcoin_node").message.as_deref(),
        Some("It is on another chain than this pool.")
    );
    assert!(
        !serde_json::to_string(&status)
            .unwrap()
            .contains("bitcoinrpc")
    );
}

/// BCHN counts its progress in transactions, which says more about the time
/// left than the height does.
#[test]
fn a_first_sync_shows_the_progress_the_bitcoin_node_reports() {
    let mut facts = node_in_order();
    facts.running = None;
    let report = facts.bitcoin_node.report.as_mut().unwrap();
    report.initial_block_download = Some(true);
    report.blocks = Some(465_000);
    report.verification_progress = Some(0.299_99);

    let status = facts.judge();

    let bitcoin_node = finding(&status, "bitcoin_node");
    assert_eq!(bitcoin_node.level, Level::Notice);
    assert_eq!(bitcoin_node.value, "Syncing, 29.9%");
    assert_eq!(bitcoin_node.detail, "block 465000 of 930000");
    assert_eq!(bitcoin_node.progress, Some(0.299_99));
    assert_eq!(status.checks.len(), 1, "nothing of the pool runs yet");
}

/// A node that reports no download flag, only heights.
#[test]
fn a_bitcoin_node_two_blocks_behind_is_syncing_by_its_heights() {
    let mut facts = node_in_order();
    let report = facts.bitcoin_node.report.as_mut().unwrap();
    report.initial_block_download = None;
    report.verification_progress = None;
    report.blocks = Some(929_999);
    assert_eq!(finding(&facts.judge(), "bitcoin_node").value, "Synced");

    let mut facts = node_in_order();
    let report = facts.bitcoin_node.report.as_mut().unwrap();
    report.initial_block_download = None;
    report.verification_progress = None;
    report.blocks = Some(929_998);
    let bitcoin_node = finding(&facts.judge(), "bitcoin_node");
    assert_eq!(bitcoin_node.value, "Syncing, 99.9%");
    assert_eq!(bitcoin_node.detail, "block 929998 of 930000");
}

/// A node that starts with an old chain has checked every block it knows and
/// is still syncing: no percentage says how far it is.
#[test]
fn a_bitcoin_node_that_knows_no_newer_block_yet_shows_no_percentage() {
    let mut facts = node_in_order();
    let report = facts.bitcoin_node.report.as_mut().unwrap();
    report.initial_block_download = Some(true);

    let bitcoin_node = finding(&facts.judge(), "bitcoin_node");

    assert_eq!(bitcoin_node.level, Level::Notice);
    assert_eq!(bitcoin_node.value, "Syncing");
    assert_eq!(bitcoin_node.detail, "block 930000");
    assert_eq!(bitcoin_node.progress, None);
}

/// BCHD 0.22.4 has no `initialblockdownload`, and its `headers` are its
/// `blocks`.
#[test]
fn a_start_that_waits_for_a_bchd_does_not_call_it_synced() {
    let mut facts = node_in_order();
    facts.running = None;
    facts.stage.stage = StartStage::WaitingForBitcoinNode;
    let report = facts.bitcoin_node.report.as_mut().unwrap();
    report.initial_block_download = None;
    report.verification_progress = None;
    report.blocks = Some(400_000);
    report.headers = Some(400_000);

    assert_eq!(
        finding(&facts.judge(), "bitcoin_node"),
        Finding::new(Level::Notice, "Syncing", "block 400000")
    );
}

#[test]
fn a_bitcoin_node_that_lost_its_network_is_found_out() {
    let mut facts = node_in_order();
    facts.bitcoin_node.alone_since = Some(NOW - (FIRST_PEER_SECS - 1));
    let bitcoin_node = finding(&facts.judge(), "bitcoin_node");
    assert_eq!(bitcoin_node.level, Level::Notice);
    assert_eq!(bitcoin_node.message, None);

    let mut facts = node_in_order();
    facts.bitcoin_node.alone_since = Some(NOW - FIRST_PEER_SECS);
    let bitcoin_node = finding(&facts.judge(), "bitcoin_node");
    assert_eq!(bitcoin_node.level, Level::Urgent);
    assert_eq!(bitcoin_node.value, "Alone");

    let mut facts = node_in_order();
    facts.bitcoin_node.height_seen_at = Some(NOW - QUIET_BLOCKS_SECS);
    let bitcoin_node = finding(&facts.judge(), "bitcoin_node");
    assert_eq!(bitcoin_node.level, Level::Notice);
    assert_eq!(bitcoin_node.detail, "no block for 2h 00m");
}

/// A regtest chain stands still, alone and without peers for days.
#[test]
fn a_quiet_regtest_node_is_in_order() {
    let mut facts = node_in_order();
    facts.is_regtest = true;
    facts.bitcoin_node.alone_since = Some(NOW - 86_000);
    facts.bitcoin_node.height_seen_at = Some(NOW - 86_000);
    facts.running.as_mut().unwrap().peers = Some(PeerCounts {
        connected: 0,
        outgoing: 0,
        incoming: 0,
    });

    assert_eq!(facts.judge().level, Level::Good);
}

#[test]
fn a_share_chain_behind_its_headers_is_syncing() {
    let mut facts = node_in_order();
    let chain = facts.running.as_mut().unwrap().share_chain.as_mut();
    let chain = chain.unwrap();
    chain.height = 4_000;
    chain.header_height = 16_000;
    chain.current = false;

    let status = facts.judge();

    let share_chain = finding(&status, "share_chain");
    assert_eq!(share_chain.level, Level::Notice);
    assert_eq!(share_chain.value, "Syncing, 25.0%");
    assert_eq!(share_chain.detail, "height 4000 of 16000");
    assert!(share_chain.message.unwrap().contains("by itself"));
    //* The open port hands out work on an old share, which is for nothing.
    let mining = finding(&status, "mining");
    assert_eq!(mining.level, Level::Notice);
    assert_eq!(mining.value, "Too early");
}

/// There is something to do: the peers' check says what.
#[test]
fn a_share_chain_that_syncs_without_peers_is_not_told_to_wait() {
    let mut facts = node_in_order();
    let running = facts.running.as_mut().unwrap();
    let chain = running.share_chain.as_mut().unwrap();
    chain.header_height = 16_000;
    chain.current = false;
    running.peers = Some(PeerCounts {
        connected: 0,
        outgoing: 0,
        incoming: 0,
    });

    let status = facts.judge();

    assert_eq!(finding(&status, "share_chain").message, None);
    assert!(finding(&status, "peers").message.is_some());
}

/// A node on chipnet stayed at height 74826 of 98549 after a restart in the
/// middle of its sync, connected and with nothing else wrong.
#[test]
fn a_share_chain_that_stays_at_its_height_is_stuck() {
    let mut facts = node_in_order();
    let chain = facts.running.as_mut().unwrap().share_chain.as_mut();
    let chain = chain.unwrap();
    chain.height = 74_826;
    chain.header_height = 98_549;
    chain.current = false;
    chain.grew_at = NOW - 599;
    let still_syncing = finding(&facts.judge(), "share_chain");
    assert_eq!(still_syncing.level, Level::Notice);
    assert_eq!(still_syncing.value, "Syncing, 75.9%");

    let mut facts = node_in_order();
    let chain = facts.running.as_mut().unwrap().share_chain.as_mut();
    let chain = chain.unwrap();
    chain.height = 74_826;
    chain.header_height = 98_549;
    chain.current = false;
    chain.grew_at = NOW - 600;
    let stuck = finding(&facts.judge(), "share_chain");
    assert_eq!(stuck.level, Level::Urgent);
    assert_eq!(stuck.value, "Stuck");
    assert_eq!(stuck.detail, "height 74826 of 98549");
    assert!(stuck.progress.is_some());
    assert!(stuck.message.unwrap().contains("added none for 10 min"));
}

/// A node that was away for days has a height of its own while it fetches the
/// headers it missed, and all that time adds no share.
#[test]
fn headers_count_until_they_reach_the_present() {
    let fetching_headers = sync_count(74_826, 90_000, false);
    assert_ne!(fetching_headers, sync_count(74_826, 90_500, false));
    assert_ne!(fetching_headers, sync_count(74_827, 90_000, false));

    let with_all_headers = sync_count(74_826, 98_549, true);
    assert_eq!(with_all_headers, sync_count(74_826, 98_550, true));
    assert_ne!(with_all_headers, sync_count(74_827, 98_550, true));
}

/// A first sync that has its headers and confirms no share is stuck too,
/// however many new headers arrive.
#[test]
fn new_headers_do_not_hide_a_sync_that_adds_no_share() {
    assert_eq!(sync_count(0, 98_549, true), sync_count(0, 98_900, true));
}

#[test]
fn a_count_is_as_old_as_its_first_sight() {
    let progress = ShareChainProgress::default();

    assert_eq!(progress.observe(7, NOW), NOW);
    assert_eq!(progress.observe(7, NOW + 60), NOW);
    assert_eq!(progress.observe(8, NOW + 120), NOW + 120);
    assert_eq!(progress.observe(8, NOW + 180), NOW + 120);
}

#[test]
fn a_share_is_new_for_some_seconds() {
    let status = node_in_order().judge();

    assert!(status.has_new_share(4));
    assert!(!status.has_new_share(3));
}

/// With no peers the quiet has its reason in the peers' check, and with a
/// wrong clock in the clock's.
#[test]
fn a_quiet_share_chain_is_explained_once() {
    let mut facts = node_in_order();
    let running = facts.running.as_mut().unwrap();
    let chain = running.share_chain.as_mut().unwrap();
    chain.current = false;
    chain.newest_share_time = (NOW - 720) as u32;
    let share_chain = finding(&facts.judge(), "share_chain");
    assert_eq!(share_chain.detail, "height 12345, 12 min ago");
    assert!(share_chain.message.unwrap().contains("P2Pool's log"));

    let mut facts = node_in_order();
    let running = facts.running.as_mut().unwrap();
    running.share_chain.as_mut().unwrap().current = false;
    facts.bitcoin_node.report.as_mut().unwrap().clock_ahead_secs = Some(600);
    assert_eq!(finding(&facts.judge(), "share_chain").message, None);

    let mut facts = node_in_order();
    let running = facts.running.as_mut().unwrap();
    running.share_chain.as_mut().unwrap().current = false;
    running.peers = Some(PeerCounts {
        connected: 0,
        outgoing: 0,
        incoming: 0,
    });
    let status = facts.judge();
    assert_eq!(finding(&status, "share_chain").message, None);
    let peers = finding(&status, "peers");
    assert_eq!(peers.level, Level::Urgent);
    assert!(peers.message.is_some());
}

/// Its peers have newer shares, which it refuses, so the chain is not quiet.
#[test]
fn a_node_that_refuses_newer_shares_is_left_behind() {
    let mut facts = node_in_order();
    facts.refuses_newer_shares = true;
    let running = facts.running.as_mut().unwrap();
    let chain = running.share_chain.as_mut().unwrap();
    chain.current = false;
    chain.newest_share_time = (NOW - 720) as u32;

    let share_chain = finding(&facts.judge(), "share_chain");

    assert_eq!(share_chain.level, Level::Urgent);
    assert_eq!(share_chain.value, "Left behind");
    assert_eq!(share_chain.detail, "stopped at height 12345, 12 min ago");
}

#[test]
fn a_node_has_five_minutes_to_find_its_first_peer() {
    let mut facts = node_in_order();
    facts.stage.since = NOW - (FIRST_PEER_SECS - 1);
    facts.running.as_mut().unwrap().peers = Some(PeerCounts {
        connected: 0,
        outgoing: 0,
        incoming: 0,
    });

    let peers = finding(&facts.judge(), "peers");

    assert_eq!(peers.level, Level::Notice);
    assert_eq!(peers.message, None);
}

#[test]
fn a_deep_split_stops_the_mining() {
    let mut facts = node_in_order();
    let chain = facts.running.as_mut().unwrap().share_chain.as_mut();
    chain.unwrap().stopped_by_split = true;

    let mining = finding(&facts.judge(), "mining");

    assert_eq!(mining.level, Level::Urgent);
    assert_eq!(mining.value, "Stopped");
}

/// A stopped chain falls behind its headers, which is no sync.
#[test]
fn a_deep_split_is_not_called_a_sync() {
    let mut facts = node_in_order();
    let chain = facts.running.as_mut().unwrap().share_chain.as_mut();
    let chain = chain.unwrap();
    chain.stopped_by_split = true;
    chain.current = false;
    chain.header_height = 12_900;

    let share_chain = finding(&facts.judge(), "share_chain");

    assert_eq!(share_chain.value, "Split");
    assert_eq!(share_chain.detail, "stopped at height 12345");
    assert_eq!(share_chain.message, None);
}

/// `wait_for_chain_sync` keeps the port closed until the chain is current.
#[test]
fn a_closed_mining_port_waits_for_the_share_chain() {
    let mut facts = node_in_order();
    let running = facts.running.as_mut().unwrap();
    running.mining.port_open = false;
    running.share_chain.as_mut().unwrap().current = false;

    let mining = finding(&facts.judge(), "mining");

    assert_eq!(mining.level, Level::Notice);
    assert_eq!(mining.value, "Waiting");
    assert_eq!(mining.detail, "for the share chain");
}

/// On a new chain every node with `wait_for_chain_sync` waits for a share of
/// another one.
#[test]
fn a_mining_port_that_waits_for_the_first_share_says_how_to_begin() {
    let mut facts = node_in_order();
    let running = facts.running.as_mut().unwrap();
    running.mining.port_open = false;
    let chain = running.share_chain.as_mut().unwrap();
    chain.current = false;
    chain.height = 0;
    chain.header_height = 0;

    let mining = finding(&facts.judge(), "mining");

    assert_eq!(mining.value, "Waiting");
    assert_eq!(mining.detail, "for the share chain");
    let message = mining.message.unwrap();
    assert!(message.contains("wait_for_chain_sync = false"));
}

#[test]
fn a_mining_port_that_waits_for_a_sync_needs_nobody_to_begin() {
    let mut facts = node_in_order();
    let running = facts.running.as_mut().unwrap();
    running.mining.port_open = false;
    let chain = running.share_chain.as_mut().unwrap();
    chain.current = false;
    chain.header_height = 12_900;

    let mining = finding(&facts.judge(), "mining");

    assert_eq!(mining.message, None);
}

/// A minute after the node has a block, work for that block is lost work.
#[test]
fn work_for_a_block_the_bitcoin_node_already_has_is_old() {
    let mut facts = node_in_order();
    facts.running.as_mut().unwrap().mining.work_height = Some(930_000);
    facts.bitcoin_node.height_seen_at = Some(NOW - NEXT_WORK_SECS);
    assert_eq!(finding(&facts.judge(), "mining").value, "Ready");

    let mut facts = node_in_order();
    facts.running.as_mut().unwrap().mining.work_height = Some(930_000);
    facts.bitcoin_node.height_seen_at = Some(NOW - NEXT_WORK_SECS - 1);
    let mining = finding(&facts.judge(), "mining");
    assert_eq!(mining.level, Level::Urgent);
    assert_eq!(mining.value, "Old work");
}

/// A node may get two blocks at once, and its next template with the second.
#[test]
fn work_two_blocks_behind_is_a_notice_until_the_wait_is_over() {
    let mut facts = node_in_order();
    facts.running.as_mut().unwrap().mining.work_height = Some(929_999);
    facts.bitcoin_node.height_seen_at = Some(NOW);
    let just_now = finding(&facts.judge(), "mining");
    assert_eq!(just_now.level, Level::Notice);
    assert_eq!(just_now.value, "Old work");

    let mut facts = node_in_order();
    facts.running.as_mut().unwrap().mining.work_height = Some(929_999);
    facts.bitcoin_node.height_seen_at = Some(NOW - NEXT_WORK_SECS - 1);
    let for_a_minute = finding(&facts.judge(), "mining");
    assert_eq!(for_a_minute.level, Level::Urgent);
    assert_eq!(for_a_minute.value, "Old work");
}

/// A pre-release BCHN warns of itself all the time.
#[test]
fn a_warning_of_the_bitcoin_node_hides_no_advice() {
    let mut facts = node_in_order();
    facts.running.as_mut().unwrap().mining.work_height = None;
    let report = facts.bitcoin_node.report.as_mut().unwrap();
    report.warnings = vec!["This is a pre-release test build".to_string()];

    let status = facts.judge();

    assert_eq!(finding(&status, "bitcoin_node").level, Level::Notice);
    let mining = finding(&status, "mining");
    assert_eq!(mining.value, "No work");
    assert!(mining.message.unwrap().contains("P2Pool has no work"));
}

/// What the dashboard counts is complete only then. A pre-release BCHN, which
/// warns of itself, has its chain all the same.
#[test]
fn a_node_is_in_sync_once_it_has_both_chains() {
    let mut in_order = node_in_order();
    let report = in_order.bitcoin_node.report.as_mut().unwrap();
    report.warnings = vec!["This is a pre-release test build".to_string()];
    assert!(in_order.judge().is_in_sync);

    let mut behind = node_in_order();
    let chain = behind.running.as_mut().unwrap().share_chain.as_mut();
    chain.unwrap().current = false;
    assert!(!behind.judge().is_in_sync);

    let mut not_asked_yet = node_in_order();
    not_asked_yet.bitcoin_node.report = None;
    assert!(!not_asked_yet.judge().is_in_sync);
}

/// A clock two minutes off costs shares: ahead its own, behind the others'.
#[test]
fn a_wrong_clock_says_whose_shares_are_lost() {
    let mut facts = node_in_order();
    facts.bitcoin_node.report.as_mut().unwrap().clock_ahead_secs = Some(45);
    let clock = finding(&facts.judge(), "clock");
    assert_eq!(clock.level, Level::Notice);
    assert_eq!(clock.value, "45 s ahead");
    assert!(
        clock
            .message
            .unwrap()
            .contains("At 2 min or more, other nodes refuse this node's shares")
    );

    let mut facts = node_in_order();
    facts.bitcoin_node.report.as_mut().unwrap().clock_ahead_secs = Some(-120);
    let clock = finding(&facts.judge(), "clock");
    assert_eq!(clock.level, Level::Urgent);
    assert_eq!(clock.value, "2 min behind");
    assert!(
        clock
            .message
            .unwrap()
            .contains("this node refuses other nodes' shares")
    );
}

/// Nobody has to be told to wait: a refused login is urgent from the first
/// second, and a node that loads its blocks for ten minutes never is.
#[test]
fn a_bitcoin_node_that_refuses_the_login_is_urgent_and_one_that_starts_is_not() {
    let mut facts = node_in_order();
    facts.running = None;
    facts.bitcoin_node.failure = Some(BitcoinNodeFailure {
        since: NOW,
        reason: "HTTP error 401".to_string(),
        kind: FailureKind::LoginRefused,
    });
    let bitcoin_node = finding(&facts.judge(), "bitcoin_node");
    assert_eq!(bitcoin_node.level, Level::Urgent);
    assert_eq!(bitcoin_node.value, "Login refused");
    assert!(
        bitcoin_node
            .message
            .unwrap()
            .contains("Check username and password")
    );

    let mut facts = node_in_order();
    facts.running = None;
    facts.bitcoin_node.failure = Some(BitcoinNodeFailure {
        since: NOW - 600,
        reason: "RPC error -28: Loading block index...".to_string(),
        kind: FailureKind::Starting,
    });
    let bitcoin_node = finding(&facts.judge(), "bitcoin_node");
    assert_eq!(bitcoin_node.level, Level::Notice);
    assert_eq!(bitcoin_node.value, "Starting");
}

/// BCHN takes no calls any more once its release is too old for its network.
#[test]
fn a_bitcoin_node_that_is_too_old_is_to_be_updated() {
    let mut facts = node_in_order();
    facts.running = None;
    facts.bitcoin_node.failure = Some(BitcoinNodeFailure {
        since: NOW,
        reason: "RPC error -100: RPC is disabled.".to_string(),
        kind: FailureKind::OutOfDate,
    });
    let bitcoin_node = finding(&facts.judge(), "bitcoin_node");
    assert_eq!(bitcoin_node.level, Level::Urgent);
    assert_eq!(bitcoin_node.value, "Out of date");
    assert!(
        bitcoin_node
            .message
            .unwrap()
            .contains("too old for the rules of its network. Update it.")
    );
}

/// It answers and has its whole chain, but not this pool's.
#[test]
fn a_bitcoin_node_of_another_chain_is_not_in_order() {
    let mut facts = node_in_order();
    facts.running = None;
    facts.stage = NodeStage {
        obstacle: Some("The node in [bitcoinrpc] is on chain \"main\".".to_string()),
        ..NodeStage::now(StartStage::WaitingForBitcoinNode)
    };

    let bitcoin_node = finding(&facts.judge(), "bitcoin_node");

    assert_eq!(bitcoin_node.level, Level::Urgent);
    assert_eq!(bitcoin_node.value, "Wrong chain");
    assert_eq!(bitcoin_node.detail, "BCHN 29.2.1, block 930000, 8 peers");
    assert!(bitcoin_node.message.unwrap().contains("\"main\""));
}

/// The offset a silent node gave last says nothing of the clock now.
#[test]
fn a_clock_is_not_judged_by_a_node_that_is_gone() {
    let mut facts = node_in_order();
    facts.bitcoin_node.report.as_mut().unwrap().clock_ahead_secs = Some(-120);
    facts.bitcoin_node.failure = Some(BitcoinNodeFailure {
        since: NOW - 5,
        reason: "HTTP error 503".to_string(),
        kind: FailureKind::Silent,
    });

    let status = facts.judge();

    assert!(status.checks.iter().all(|check| check.name != "clock"));
}
