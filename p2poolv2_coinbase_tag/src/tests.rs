// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::examples::{escape, examples, parse, unescape};

/// The node line of BCHN 29.2.1 and the chain line of the tests.
const BCHN: &str = "/Bitcoin Cash Node:29.2.1(EB32.0)/";
const CHAIN: &[u8] = b"zg690z";

#[test]
fn a_name_of_letters_digits_spaces_and_punctuation_passes() {
    assert_eq!(
        check_coinbase_name("My Pool_2.0-eu", MIN_OPERATOR_ROOM),
        Ok(())
    );
}

#[test]
fn an_empty_name_passes() {
    assert_eq!(check_coinbase_name("", MIN_OPERATOR_ROOM), Ok(()));
}

#[test]
fn an_email_is_refused() {
    let error = check_coinbase_name("pool@example.com", MIN_OPERATOR_ROOM).unwrap_err();
    assert!(error.contains("'@'"), "{error}");
}

#[test]
fn a_cashaddr_with_its_prefix_is_refused() {
    let error = check_coinbase_name("bchtest:qpm2qsznhks23z76", MIN_OPERATOR_ROOM).unwrap_err();
    assert!(error.contains("':'"), "{error}");
}

#[test]
fn an_address_like_word_is_refused() {
    for word in [
        "qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a",
        "x qpzry9x8gf2tvdw0s3jn5",
        "QPZRY9X8GF2TVDW0S3JN54",
        "1A2b3C4d5E6f7G8h9J1k2M",
        "deadbeef00112233445566",
    ] {
        let error = check_coinbase_name(word, MAX_COINBASE_TAG_BYTES).unwrap_err();
        assert!(error.contains("may be an address"), "{word}: {error}");
    }
}

#[test]
fn a_base58_word_one_character_short_of_the_limit_passes() {
    assert_eq!(
        check_coinbase_name("1A2b3C4d5E6f7G8h9J1", MIN_OPERATOR_ROOM),
        Ok(())
    );
}

#[test]
fn a_name_over_the_length_is_refused() {
    let error = check_coinbase_name("This Pool Name Is Too Long", MIN_OPERATOR_ROOM).unwrap_err();
    assert!(error.contains("more than the 24 allowed"), "{error}");
}

#[test]
fn a_slash_the_separator_and_a_letter_outside_ascii_are_refused() {
    assert!(check_coinbase_name("MyPool/1.0", MIN_OPERATOR_ROOM).is_err());
    assert!(check_coinbase_name("Pool\u{f}Other", MIN_OPERATOR_ROOM).is_err());
    assert!(check_coinbase_name("Pool\u{e9}", MIN_OPERATOR_ROOM).is_err());
}

#[test]
fn a_name_that_fits_is_written_as_given_without_a_change() {
    for given in ["  My Pool  ", "/My Pool/", " / My Pool / "] {
        assert_eq!(
            fit_coinbase_name(given, MIN_OPERATOR_ROOM),
            CoinbaseName {
                name: "My Pool".to_string(),
                change: None
            },
            "{given:?}"
        );
    }
}

#[test]
fn a_long_name_is_cut_to_fit_and_says_so() {
    let fitted = fit_coinbase_name("This Pool Name Is Too Long", MIN_OPERATOR_ROOM);
    assert_eq!(fitted.name, "This Pool Name Is Too Lo");
    let change = fitted.change.unwrap();
    assert!(
        change.contains("is cut to \"This Pool Name Is Too Lo\""),
        "{change}"
    );
}

#[test]
fn a_name_that_still_breaks_a_rule_is_left_out_and_says_why() {
    let fitted = fit_coinbase_name("pool@example.com", MIN_OPERATOR_ROOM);
    assert_eq!(fitted.name, "");
    let change = fitted.change.unwrap();
    assert!(
        change.contains("'@'") && change.ends_with("it is left out"),
        "{change}"
    );
}

#[test]
fn a_non_ascii_name_is_left_out_without_a_panic() {
    let fitted = fit_coinbase_name(&"\u{e9}".repeat(30), MIN_OPERATOR_ROOM);
    assert_eq!(fitted.name, "");
    assert!(fitted.change.is_some());
}

#[test]
fn an_operator_not_given_is_unknown_without_a_change() {
    for given in [
        None,
        Some(""),
        Some("  "),
        Some("P2Poolv2"),
        Some("/P2Poolv2/"),
    ] {
        assert_eq!(
            operator_line(given, MIN_OPERATOR_ROOM),
            CoinbaseName {
                name: UNKNOWN_OPERATOR.to_string(),
                change: None
            },
            "{given:?}"
        );
    }
}

#[test]
fn an_operator_left_out_is_unknown_and_says_why() {
    let operator = operator_line(Some("bitcoincash:qpm2qsznhks23z76"), MIN_OPERATOR_ROOM);
    assert_eq!(operator.name, UNKNOWN_OPERATOR);
    assert!(operator.change.unwrap().contains("':'"));
}

#[test]
fn the_operator_room_is_what_the_node_and_chain_lines_leave() {
    assert_eq!(operator_room("BCHN 29.2.1", CHAIN), 36);
    assert_eq!(operator_room(UNKNOWN_NODE, CHAIN), 40);
    assert_eq!(
        operator_room(&"n".repeat(MAX_NODE_LINE_LENGTH), CHAIN),
        MIN_OPERATOR_ROOM
    );
    assert_eq!((MIN_OPERATOR_ROOM, MAX_NODE_LINE_LENGTH), (24, 23));
}

#[test]
fn the_node_software_is_named_as_operators_know_it() {
    for (subversion, line) in [
        (BCHN, "BCHN 29.2.1"),
        ("/Knuth:1.7.0/", "Knuth 1.7.0"),
        ("/bchd:0.22.4/", "BCHD 0.22.4"),
        ("/Flowee:2025.10.1/", "Flowee 2025.10.1"),
        (
            "/A Very Long Node Software:1.0.0/",
            "A Very Long Node 1.0.0",
        ),
    ] {
        assert_eq!(
            node_software_line(subversion, MAX_NODE_LINE_LENGTH),
            Ok(line.to_string()),
            "{subversion}"
        );
    }
}

#[test]
fn node_software_beside_the_longest_label_keeps_its_version() {
    let room = software_room("label-08");
    assert_eq!(room, 14);
    assert_eq!(
        node_software_line("/Flowee:2025.10.1/", room),
        Ok("Flow 2025.10.1".to_string())
    );
    assert_eq!(
        node_software_line("/A Very Long Node Software Name/", room),
        Ok("A Very Long No".to_string())
    );
}

#[test]
fn node_software_the_rules_leave_out_says_why() {
    let error = node_software_line("/Cash+Node:1.0/", MAX_NODE_LINE_LENGTH).unwrap_err();
    assert!(error.contains("'+'"), "{error}");
    assert!(node_software_line("", MAX_NODE_LINE_LENGTH).is_err());
}

#[test]
fn the_node_line_is_the_software_then_the_label_or_unknown() {
    assert_eq!(node_line("BCHN 29.2.1", "node1"), "BCHN 29.2.1 node1");
    assert_eq!(node_line("", "node1"), "node1");
    assert_eq!(node_line("BCHN 29.2.1", ""), "BCHN 29.2.1");
    assert_eq!(node_line("", ""), UNKNOWN_NODE);
}

#[test]
fn every_line_of_a_tag_is_written_empty_or_not() {
    assert_eq!(
        coinbase_tag("CyberAshven", "BCHN 29.2.1", CHAIN),
        b"P2Poolv2\x0fCyberAshven\x0fBCHN 29.2.1\x0fzg690z"
    );
    assert_eq!(coinbase_tag("", "", CHAIN), b"P2Poolv2\x0f\x0f\x0fzg690z");
}

#[test]
fn a_fitted_tag_says_what_was_done_to_each_name() {
    let fitted = fit_coinbase_tag(
        TagNames {
            operator: Some("pool@example.com"),
            subversion: Some("/Cash+Node:1.0/"),
            node_label: Some("node-label"),
        },
        CHAIN,
    );
    assert_eq!(fitted.operator, UNKNOWN_OPERATOR);
    assert_eq!(fitted.node, "node-lab");
    let names: Vec<TagName> = fitted.changes.iter().map(|change| change.name).collect();
    assert_eq!(
        names,
        [TagName::NodeLabel, TagName::NodeSoftware, TagName::Operator]
    );
}

#[test]
fn a_fitted_tag_of_names_as_given_has_no_change() {
    let fitted = fit_coinbase_tag(
        TagNames {
            operator: Some("/ViaBTC/"),
            subversion: Some(BCHN),
            node_label: None,
        },
        CHAIN,
    );
    assert_eq!(fitted.bytes, b"P2Poolv2\x0fViaBTC\x0fBCHN 29.2.1\x0fzg690z");
    assert_eq!(fitted.changes, []);
}

/// The node line is fitted first, so the operator line takes the room it
/// leaves and is the only line cut by a longer node line.
#[test]
fn the_operator_line_is_the_last_line_cut() {
    let name = "The Cyber Ashven Test Pool on Chipnet Number Two";
    let beside = |subversion: Option<&str>, node_label: Option<&str>| {
        fit_coinbase_tag(
            TagNames {
                operator: Some(name),
                subversion,
                node_label,
            },
            CHAIN,
        )
    };
    let unknown = beside(None, None);
    let bchn = beside(Some(BCHN), None);
    let longest = beside(
        Some("/Bitcoin Cash Node:129.20.10(EB32.0)/"),
        Some("label-08"),
    );
    assert_eq!(
        [
            unknown.operator.len(),
            bchn.operator.len(),
            longest.operator.len()
        ],
        [40, 36, 24]
    );
    assert_eq!(longest.node, "BCHN 129.20.10 label-08");
    for tag in [unknown, bchn, longest] {
        assert_eq!(tag.bytes.len(), MAX_COINBASE_TAG_BYTES);
    }
}

#[test]
fn a_tag_of_this_share_chain_passes_the_check() {
    assert_eq!(
        check_coinbase_tag(b"P2Poolv2\x0fminer\x0fKnuth 1.7.0\x0fzg690z", CHAIN),
        Ok(())
    );
}

#[test]
fn the_check_says_why_a_tag_is_not_attributed() {
    for (tag, reason) in [
        (
            &b"P2Poolv2\x0fminer\x0f\x0fqqqqqq"[..],
            "another share chain",
        ),
        (b"P2Poolv2\x0fminer\x0fKnuth 1.7.0", "lacks"),
        (b"P2Poolv2\x0fme@pool.io\x0f\x0fzg690z", "its operator line"),
        (
            b"P2Poolv2\x0f\x0fqpzry9x8gf2tvdw0s3jn54\x0fzg690z",
            "its node line",
        ),
        (
            b"P2Poolv2\x0fminer\x0f\x0fzg690z\x0fpool.io/x",
            "a later line",
        ),
        (b"MyPool\x0fminer\x0f\x0fzg690z", "does not start"),
        (b"P2Poolv2\x0f\xff\x0f\x0fzg690z", "not text"),
        (&[b'x'; 65], "more than 64"),
    ] {
        let error = check_coinbase_tag(tag, CHAIN).unwrap_err();
        assert!(error.contains(reason), "{}: {error}", escape(tag));
    }
}

#[test]
fn the_chain_line_of_a_tag_is_six_cashaddr_characters() {
    assert_eq!(
        tag_chain_line(b"P2Poolv2\x0fA\x0fB\x0fzg690z\x0flater"),
        Some("zg690z")
    );
    for tag in [
        &b"P2Poolv2\x0fA\x0fB\x0fzg690"[..],
        b"P2Poolv2\x0fA\x0fB\x0fzg690zq",
        b"P2Poolv2\x0fA\x0fB\x0fzg690b",
        b"P2Poolv2\x0fA\x0fB",
        b"P2Poolv2 A B zg690z",
    ] {
        assert_eq!(tag_chain_line(tag), None, "{}", escape(tag));
    }
}

// What: every tag example of the shared file is written byte for byte, and
// every tag written passes the check of its share chain and reads back.
// Why: P2Pool and the clients that mine on it fill the same tag from the
// same names; other programs test against the same file.
// Look here if: a tag differs from the one another program writes.
#[test]
fn every_tag_example_is_written_byte_for_byte() {
    let examples = examples().unwrap();
    assert!(examples.tags.len() >= 30);
    for example in &examples.tags {
        let fitted = fit_coinbase_tag(example.names(), &example.chain);
        assert_eq!(
            escape(&fitted.bytes),
            escape(&example.tag),
            "{}",
            example.case
        );
        assert_eq!(
            check_coinbase_tag(&fitted.bytes, &example.chain),
            Ok(()),
            "{}",
            example.case
        );
        assert_eq!(
            tag_chain_line(&fitted.bytes).map(str::as_bytes),
            Some(&example.chain[..]),
            "{}",
            example.case
        );
    }
}

// What: the lines fitted before the chain line is known give the same tag
// as the whole tag fitted with it, for every tag example.
// Why: a client fits its lines at start and learns the chain line from the
// first job of the pool.
// Look here if: a client writes another tag than the node for the same names.
#[test]
fn lines_fitted_before_the_chain_line_give_the_same_tag() {
    for example in &examples().unwrap().tags {
        let lines = fit_coinbase_lines(example.names());
        let tag = fit_coinbase_tag(example.names(), &example.chain);
        assert_eq!(
            (&lines.operator, &lines.node, &lines.changes),
            (&tag.operator, &tag.node, &tag.changes),
            "{}",
            example.case
        );
        assert_eq!(
            coinbase_tag(&lines.operator, &lines.node, &example.chain),
            example.tag,
            "{}",
            example.case
        );
    }
}

// What: every job example of the shared file reads its chain line, or none.
// Why: a client copies the chain line of the pool it mines on from its job,
// and writes no share-chain tag at a pool without one.
// Look here if: a declared job names no share chain, or the wrong one.
#[test]
fn every_job_example_reads_its_chain_line() {
    let examples = examples().unwrap();
    assert!(examples.jobs.len() >= 15);
    for example in &examples.jobs {
        assert_eq!(
            job_chain_line(&example.prefix, &example.suffix, example.extranonce),
            example.chain,
            "{}",
            example.case
        );
    }
}

// What: every check example of the shared file gives its result.
// Why: a node and an explorer attribute a declared block to a share chain
// by the same rules.
// Look here if: a declared job warns that its blocks are not attributed.
#[test]
fn every_check_example_gives_its_result() {
    let examples = examples().unwrap();
    assert!(examples.checks.len() >= 10);
    for example in &examples.checks {
        assert_eq!(
            check_coinbase_tag(&example.tag, &example.chain).is_ok(),
            example.attributed,
            "{}",
            example.case
        );
    }
}

#[test]
fn a_field_escapes_round_trip() {
    let bytes = b"P2Poolv2\x0fMy\tPool \\ \xc3\xa9";
    assert_eq!(escape(bytes), "P2Poolv2\\x0fMy\\tPool \\\\ \\xc3\\xa9");
    assert_eq!(unescape(&escape(bytes)).unwrap(), bytes);
}

#[test]
fn a_line_that_cannot_be_read_is_named() {
    for (text, reason) in [
        ("# fine\nnope\tx\n", "line 2"),
        (
            "tag\tcase\t\\q\t<unset>\t<unset>\tzg690z\tx",
            "unknown escape",
        ),
        (
            "tag\tcase\t\\xZZ\t<unset>\t<unset>\tzg690z\tx",
            "hex digits",
        ),
        ("job\tcase\t0\t\t8\t<none>", "odd count"),
        ("job\tcase\t\t\teight\t<none>", "not a number"),
        ("check\tcase\tx\tzg690z\tmaybe", "neither ok nor bad"),
    ] {
        let error = parse(text).unwrap_err();
        assert!(error.contains(reason), "{text:?}: {error}");
    }
}

#[test]
fn carriage_returns_comments_and_empty_lines_are_skipped() {
    let examples =
        parse("# comment\r\n\r\ncheck\tcase\tP2Poolv2\\x0f\\x0f\\x0fzg690z\tzg690z\tok\r\n")
            .unwrap();
    assert_eq!(examples.checks.len(), 1);
    assert!(examples.checks[0].attributed);
}
