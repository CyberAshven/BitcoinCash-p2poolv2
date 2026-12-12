// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

#[test]
fn stage_is_none_until_some_recent_work_desires_a_newer_version() {
    assert_eq!(stage_of(0, 0, false), UpgradeStage::None);
    assert_eq!(stage_of(1, 0, false), UpgradeStage::Available);
}

#[test]
fn stage_turns_expected_at_the_activation_percent_of_recent_work() {
    assert_eq!(
        stage_of(SHARE_VERSION_ACTIVATION_PERCENT - 1, 0, false),
        UpgradeStage::Available
    );
    assert_eq!(
        stage_of(SHARE_VERSION_ACTIVATION_PERCENT, 0, false),
        UpgradeStage::Expected
    );
}

#[test]
fn stage_turns_imminent_at_the_activation_percent_of_the_vote_span() {
    assert_eq!(
        stage_of(100, SHARE_VERSION_ACTIVATION_PERCENT - 1, false),
        UpgradeStage::Expected
    );
    assert_eq!(
        stage_of(100, SHARE_VERSION_ACTIVATION_PERCENT, false),
        UpgradeStage::Imminent
    );
    // The vote span decides even when recent work has fallen back.
    assert_eq!(
        stage_of(0, SHARE_VERSION_ACTIVATION_PERCENT, false),
        UpgradeStage::Imminent
    );
}

#[test]
fn a_newer_share_makes_the_node_behind_whatever_the_counts() {
    assert_eq!(stage_of(0, 0, true), UpgradeStage::Behind);
    assert_eq!(stage_of(100, 100, true), UpgradeStage::Behind);
}

#[test]
fn every_stage_but_none_tells_the_operator_what_to_do() {
    assert_eq!(message_of(UpgradeStage::None, 2, 0), None);
    let available = message_of(UpgradeStage::Available, 2, 12).unwrap();
    assert!(available.contains("share version (2)") && available.contains("12%"));
    let expected = message_of(UpgradeStage::Expected, 2, 61).unwrap();
    assert!(expected.contains("61%") && expected.contains("three days"));
    let imminent = message_of(UpgradeStage::Imminent, 2, 90).unwrap();
    assert!(imminent.contains("at any share") && imminent.contains("now"));
    let behind = message_of(UpgradeStage::Behind, 2, 0).unwrap();
    assert!(behind.contains("version 2") && behind.contains("no longer follows"));
}

/// The stages order by urgency, so a caller can compare them.
#[test]
fn stages_order_by_urgency() {
    assert!(UpgradeStage::None < UpgradeStage::Available);
    assert!(UpgradeStage::Available < UpgradeStage::Expected);
    assert!(UpgradeStage::Expected < UpgradeStage::Imminent);
    assert!(UpgradeStage::Imminent < UpgradeStage::Behind);
}

/// nextest runs each test in its own process, so this sighting stays here.
#[test]
fn a_refused_newer_share_shows_at_once_in_the_current_status() {
    let before = current();
    assert_eq!(before.stage, UpgradeStage::None);
    assert_eq!(before.message, None);
    assert_eq!(before.running_version, MAX_SUPPORTED_SHARE_VERSION);

    note_unsupported_version(MAX_SUPPORTED_SHARE_VERSION + 1);
    let after = current();
    assert_eq!(after.stage, UpgradeStage::Behind);
    assert_eq!(after.newer_version, Some(MAX_SUPPORTED_SHARE_VERSION + 1));
    assert!(after.newer_share_seen_at.is_some());
    assert!(after.message.unwrap().contains("Upgrade the node now"));
}

#[test]
fn the_status_serializes_with_snake_case_stages() {
    let status = UpgradeStatus {
        stage: UpgradeStage::Imminent,
        ..UpgradeStatus::default()
    };
    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["stage"], "imminent");
    assert_eq!(json["newer_version"], serde_json::Value::Null);
}
