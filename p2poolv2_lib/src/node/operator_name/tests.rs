// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::accounting::OutputPair;
use crate::config::StratumConfig;
use crate::config::coinbase_tag::{
    MAX_COINBASE_TAG_BYTES, MAX_NODE_LINE_LENGTH, TagNames, fit_coinbase_tag, operator_room,
};
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::stratum::session::{EXTRANONCE1_SIZE, EXTRANONCE2_SIZE};
use crate::stratum::work::block_template::parse_flags;
use crate::stratum::work::coinbase::{
    MAX_COINBASE_SCRIPT_SIG_BYTES, build_coinbase, parse_bitcoin_coinbase_fields,
};
use crate::stratum::work::coinbase_tag::coinbase_tag_for_node;
use crate::test_utils::make_test_address;
use crate::test_utils::test_share_chain_id;
use bitcoin::Amount;
use bitcoin::hashes::{Hash, sha256};
use bitcoin::transaction::Version;
use bitcoindrpc::BitcoinRpcConfig;
use tempfile::tempdir;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The word lists are held at the size the collision odds are counted
/// over, spelled out here rather than only through
/// [`WORD_LIST_LENGTH`]: a list that shrinks together with the constant
/// it is checked against still fails here.
#[test]
fn the_word_lists_hold_five_hundred_words_each() {
    assert_eq!(word_count(ADJECTIVES), 500, "the adjective list");
    assert_eq!(word_count(NOUNS), 500, "the noun list");
}

/// A name the first start needs is written down and read back, so the
/// tag carries the same operator after a restart.
#[test]
fn a_generated_operator_name_survives_a_restart() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");

    let first = resolve_operator_name(None, &name_file);

    assert!(name_file.exists(), "the name is written on the first start");
    let second = resolve_operator_name(None, &name_file);
    assert_eq!(first, second, "the same name is read on the next start");
}

/// A configured `pool_signature` is written as it is, and the file of
/// generated names is left alone: removing the setting later brings the
/// generated name back.
#[test]
fn a_configured_signature_wins_and_the_generated_name_is_kept() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");
    let generated = resolve_operator_name(None, &name_file);

    let configured = resolve_operator_name(Some("CyberAshven"), &name_file);

    assert_eq!(configured, "CyberAshven");
    let after = resolve_operator_name(None, &name_file);
    assert_eq!(after, generated, "the generated name comes back");
}

/// The old defaults of `pool_signature` named no operator: each gives a
/// generated name, never `Unknown` and never `P2Poolv2`.
#[test]
fn blank_and_legacy_signatures_generate_a_name() {
    let dir = tempdir().unwrap();
    let blank = resolve_operator_name(Some("   "), &dir.path().join("blank_name"));
    let legacy = resolve_operator_name(Some("P2Poolv2"), &dir.path().join("legacy_name"));

    assert_ne!(blank, UNKNOWN_OPERATOR);
    assert_ne!(blank, COINBASE_TAG_MARKER);
    assert_ne!(legacy, UNKNOWN_OPERATOR);
    assert_ne!(legacy, COINBASE_TAG_MARKER);
}

/// The first and the last pair of words, and one between, each hold
/// only letters, fit the guaranteed operator room and are names the tag
/// keeps, so the line is never cut and never left out.
#[test]
fn a_generated_name_passes_the_coinbase_name_rules() {
    let first = name_at(0, 0);
    let last = name_at(WORD_LIST_LENGTH - 1, WORD_LIST_LENGTH - 1);
    let between = name_at(217, 388);

    assert_eq!(
        check_coinbase_name(&first, MIN_OPERATOR_ROOM),
        Ok(()),
        "the first pair gives {first:?}"
    );
    assert_eq!(
        check_coinbase_name(&last, MIN_OPERATOR_ROOM),
        Ok(()),
        "the last pair gives {last:?}"
    );
    assert_eq!(
        check_coinbase_name(&between, MIN_OPERATOR_ROOM),
        Ok(()),
        "a pair between gives {between:?}"
    );
    assert_ne!(first, last, "different pairs give different names");
}

/// Two words of ten letters joined are twenty, and twenty letters with
/// no `I`, `O` or `l` read as a base58 address: the tag leaves such a
/// name out and writes `Unknown`. This is why no noun is longer than
/// nine letters.
#[test]
fn a_twenty_letter_name_reads_as_an_address() {
    assert!(check_coinbase_name("FastidiousTambourine", MIN_OPERATOR_ROOM).is_err());
}

/// The longest adjective joined to the longest noun stays below the
/// address guard and passes the name rules, so no pair of words can be
/// left out of the tag.
#[test]
fn the_longest_generated_name_stays_below_the_address_guard() {
    let longest = longest_generated_name();

    assert_eq!(longest.len(), MAX_ADJECTIVE_LENGTH + MAX_NOUN_LENGTH);
    assert!(longest.len() < ADDRESS_LIKE_WORD_LENGTH);
    assert_eq!(check_coinbase_name(&longest, MIN_OPERATOR_ROOM), Ok(()));
}

/// The longest adjective joined to the longest noun.
fn longest_generated_name() -> String {
    let adjective = ADJECTIVES.split(' ').max_by_key(|word| word.len()).unwrap();
    let noun = NOUNS.split(' ').max_by_key(|word| word.len()).unwrap();
    format!("{adjective}{noun}")
}

/// The longest node line, 23 characters of software and label, leaves
/// the operator line its floor of 24 characters. The longest generated
/// name is 19, so the tag writes it whole, with nothing cut or left out,
/// within the 64 bytes of a tag.
#[test]
fn the_longest_generated_name_beside_the_longest_node_line_is_whole() {
    let longest = longest_generated_name();

    let tag = fit_coinbase_tag(
        TagNames {
            operator: Some(&longest),
            subversion: Some("/Bitcoin Cash Node:129.20.10(EB32.0)/"),
            node_label: Some("label-08"),
        },
        test_share_chain_id().as_bytes(),
    );

    assert_eq!(tag.node, "BCHN 129.20.10 label-08");
    assert_eq!(tag.node.len(), MAX_NODE_LINE_LENGTH);
    assert_eq!(
        operator_room(&tag.node, test_share_chain_id().as_bytes()),
        MIN_OPERATOR_ROOM
    );
    assert_eq!(tag.operator, longest, "the name is written whole");
    assert!(tag.changes.is_empty(), "nothing is cut or left out");
    assert_eq!(
        tag.bytes.len(),
        MAX_COINBASE_TAG_BYTES - (MIN_OPERATOR_ROOM - longest.len())
    );
}

/// That tag, in a coinbase at the largest of every other push (height,
/// aux flags, nanosecond time and extranonce), keeps the scriptSig
/// within the 100 bytes Bitcoin Cash takes, and peers read it back as
/// the same bytes.
#[test]
fn the_longest_generated_tag_fits_the_scriptsig_at_its_largest() {
    let tag = fit_coinbase_tag(
        TagNames {
            operator: Some(&longest_generated_name()),
            subversion: Some("/Bitcoin Cash Node:129.20.10(EB32.0)/"),
            node_label: Some("label-08"),
        },
        test_share_chain_id().as_bytes(),
    );

    let coinbase = build_coinbase(
        Version::TWO,
        &[OutputPair {
            address: make_test_address(1),
            amount: Amount::from_sat(312_500_000),
        }],
        499_999_999,
        parse_flags(Some("062f626368642f".to_string())).unwrap(),
        None,
        &tag.bytes,
        Some(sha256::Hash::all_zeros()),
        u64::MAX,
        Some(&[0xff; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        Some(MergeMiningCommitment::empty()),
        None,
    )
    .unwrap();

    assert!(coinbase.input[0].script_sig.len() <= MAX_COINBASE_SCRIPT_SIG_BYTES);
    assert_eq!(
        parse_bitcoin_coinbase_fields(&coinbase)
            .unwrap()
            .pool_signature,
        tag.bytes
    );
}

/// `Unknown` is the opt-out: the operator line stays `Unknown` and no
/// name is generated or written.
#[test]
fn unknown_opts_out_and_writes_no_file() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");

    let name = resolve_operator_name(Some("Unknown"), &name_file);

    assert_eq!(name, UNKNOWN_OPERATOR);
    assert!(!name_file.exists(), "an opted-out node keeps no name");
}

/// A configured name is passed on as it is, so the tag rules fit it as
/// they fit the same name from a Job Declaration client: `unknown` in
/// lower case is a name like any other, not the opt-out.
#[test]
fn a_configured_name_is_passed_on_as_it_is() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");

    let name = resolve_operator_name(Some("unknown"), &name_file);

    assert_eq!(name, "unknown");
    assert!(!name_file.exists(), "a named node keeps no generated name");
}

/// An opted-out node writes, byte for byte, the tag of a node that
/// names no operator, the tag every such node wrote before names were
/// generated. The blanks and slashes at its ends are dropped by the tag
/// rules, as for any name.
#[test]
fn an_opted_out_tag_is_the_tag_of_a_node_with_no_operator() {
    let dir = tempdir().unwrap();
    let opted_out = resolve_operator_name(Some(" /Unknown/ "), &dir.path().join("operator_name"));
    let subversion = "/Bitcoin Cash Node:29.2.1(EB32.0)/";
    let chain_line = test_share_chain_id();

    let opted_out_tag = fit_coinbase_tag(
        TagNames {
            operator: Some(&opted_out),
            subversion: Some(subversion),
            node_label: Some("node1"),
        },
        chain_line.as_bytes(),
    );
    let unnamed_tag = fit_coinbase_tag(
        TagNames {
            operator: None,
            subversion: Some(subversion),
            node_label: Some("node1"),
        },
        chain_line.as_bytes(),
    );

    assert_eq!(opted_out_tag.bytes, unnamed_tag.bytes);
    assert!(
        opted_out_tag.changes.is_empty(),
        "nothing is cut or left out"
    );
}

/// The trim drops a vertical tab at the end of `P2Poolv2` as the tag
/// does. Kept, the resolver would pass the old default through as a
/// name, and the tag, which trims it, would write `Unknown`; read as the
/// tag reads it, it names no operator and gets a generated name.
#[test]
fn the_old_default_with_a_vertical_tab_generates_a_name() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");

    let name = resolve_operator_name(Some("P2Poolv2\x0b"), &name_file);

    assert_eq!(
        fs::read_to_string(&name_file).ok(),
        Some(name),
        "the name in use is the one generated and kept"
    );
}

/// A Bitcoin Cash node with no operator name gets a generated one,
/// kept beside the store.
#[test]
fn a_bitcoin_cash_node_fills_an_unnamed_signature() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");

    let signature = operator_signature(Chain::BitcoinCash, Some("P2Poolv2"), &name_file);

    let held = fs::read_to_string(&name_file).unwrap();
    assert_eq!(signature, Some(held));
}

/// The Bitcoin chain is left as it was: the configured signature as it
/// is, and no name file.
#[test]
fn a_bitcoin_node_keeps_its_configured_signature() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");

    let signature = operator_signature(Chain::Bitcoin, Some("P2Poolv2"), &name_file);

    assert_eq!(signature.as_deref(), Some("P2Poolv2"));
    assert!(!name_file.exists(), "the Bitcoin chain generates no name");
}

/// A Bitcoin node with no signature still has none.
#[test]
fn a_bitcoin_node_without_a_signature_keeps_none() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");

    let signature = operator_signature(Chain::Bitcoin, None, &name_file);

    assert_eq!(signature, None);
    assert!(!name_file.exists(), "the Bitcoin chain generates no name");
}

/// The name is written through a temporary file that is renamed over
/// the name file, so none is left beside it.
#[test]
fn writing_the_name_leaves_no_temporary_file() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");

    resolve_operator_name(None, &name_file);

    assert!(name_file.exists());
    assert!(!name_file.with_extension("tmp").exists());
}

/// A file that does not hold a usable name is replaced with one, and
/// the unusable name is never written to the tag.
#[test]
fn a_file_holding_no_name_is_replaced() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");
    fs::write(&name_file, "Not A Name!").unwrap();

    let name = resolve_operator_name(None, &name_file);

    assert_ne!(name, "Not A Name!");
    assert_eq!(
        fs::read_to_string(&name_file).unwrap().trim(),
        name,
        "the file holds the name in use"
    );
    assert_eq!(resolve_operator_name(None, &name_file), name);
}

/// The name beside the store is made when its directory is missing,
/// the way a store directory that a first start creates is.
#[test]
fn the_name_is_written_into_a_missing_directory() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("data").join("operator_name");

    let name = resolve_operator_name(None, &name_file);

    assert_eq!(
        fs::read_to_string(&name_file).unwrap().trim(),
        name,
        "the directory is made and the name kept"
    );
}

/// The one invariant the injection point promises: a name the resolver
/// fills in when `pool_signature` names none behaves exactly as the same
/// name written in the config. Both build the tag through
/// `coinbase_tag_for_node`, byte for byte, so nothing downstream can tell
/// a generated operator from a configured one.
#[tokio::test]
async fn the_generated_name_gives_the_same_tag_as_a_configured_one() {
    let dir = tempdir().unwrap();
    let name_file = dir.path().join("operator_name");
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": {"subversion": "/Bitcoin Cash Node:29.2.1(EB32.0)/"},
            "error": null,
            "id": 0
        })))
        .mount(&mock_server)
        .await;
    let bitcoinrpc = BitcoinRpcConfig {
        url: mock_server.uri(),
        username: "p2pool".to_string(),
        password: "p2pool".to_string(),
    };

    // The node's path: the configured slot names none, so the resolver
    // fills it from the file beside the store and the tag is built from
    // the filled slot.
    let mut generated_stratum = StratumConfig::new_for_test_default();
    generated_stratum.pool_signature = Some(resolve_operator_name(
        generated_stratum.pool_signature.as_deref(),
        &name_file,
    ));
    let generated_tag = coinbase_tag_for_node(
        &generated_stratum.parse().unwrap(),
        &bitcoinrpc,
        test_share_chain_id(),
    )
    .await;

    // The operator's path: the very same name written in the config.
    let held_name = fs::read_to_string(&name_file).unwrap();
    let mut configured_stratum = StratumConfig::new_for_test_default();
    configured_stratum.pool_signature = Some(held_name.trim().to_string());
    let configured_tag = coinbase_tag_for_node(
        &configured_stratum.parse().unwrap(),
        &bitcoinrpc,
        test_share_chain_id(),
    )
    .await;

    assert_eq!(
        generated_tag.as_bytes(),
        configured_tag.as_bytes(),
        "the tag carries the name the same way however it was chosen"
    );
}
