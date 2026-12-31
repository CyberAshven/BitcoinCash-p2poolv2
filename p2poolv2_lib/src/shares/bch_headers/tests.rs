// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::shares::bch_asert::tests::{
    CHIPNET_AROUND_ACTIVATION, CHIPNET_PAIRS, MAINNET_PAIRS, chipnet_times_around_activation,
    header,
};
use crate::shares::bch_asert::{U256, get_compact, median_time_past};
use bitcoin::TxMerkleNode;
use bitcoin::block::Version;
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::hashes::Hash;
use std::collections::HashMap;

/// A known header on ten-minute blocks: ticks `600 * height` and a next
/// block of 600 ticks, as every header before a switch has.
pub(crate) fn ten_minute_header(height: u32, header: Header) -> KnownBchHeader {
    KnownBchHeader {
        height,
        header,
        ticks: i64::from(height) * 600,
        next_interval: 600,
    }
}

/// A known parent from a real pair, at its real height.
fn known(height: u32, hex_header: &str) -> KnownBchHeader {
    ten_minute_header(height, header(hex_header))
}

/// No ancestors known beyond the parent.
fn no_ancestors(_: &BlockHash) -> Option<KnownBchHeader> {
    None
}

/// Just after the child's own time, as a node would check it on arrival.
fn now_for(child: &Header) -> u32 {
    child.time + 1
}

#[test]
fn real_mainnet_children_pass_the_exact_check() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    for (parent_height, parent_hex, child_hex) in MAINNET_PAIRS {
        let parent = known(parent_height, parent_hex);
        let child = header(child_hex);
        let checked = rules
            .check(&child, &parent, no_ancestors, now_for(&child))
            .unwrap();
        assert_eq!(checked.height, parent_height + 1);
        assert_eq!(checked.header, child);
        assert_eq!(checked.ticks, parent.ticks + 600);
        assert_eq!(checked.next_interval, 600);
    }
}

/// Below the anchor, and on a network without one, a block has 1 to 600
/// ticks for each block up to it.
#[test]
fn ticks_below_the_anchor_are_one_to_six_hundred_a_block() {
    let mainnet = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    assert!(!mainnet.possible_ticks(661_646, 661_645));
    assert!(mainnet.possible_ticks(661_646, 661_646));
    assert!(mainnet.possible_ticks(661_646, 396_987_600));
    assert!(!mainnet.possible_ticks(661_646, 396_987_601));
    let regtest = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    assert!(regtest.possible_ticks(0, 0));
    assert!(!regtest.possible_ticks(0, 1));
    assert!(!regtest.possible_ticks(1, 0));
    assert!(regtest.possible_ticks(1, 1));
}

/// Mainnet's anchor, block 661,647, has exactly 396,988,200 ticks, and every
/// block above it at least one more than the one before.
#[test]
fn ticks_from_the_anchor_on_are_no_fewer_than_the_anchors() {
    let mainnet = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    assert!(!mainnet.possible_ticks(661_647, 396_988_199));
    assert!(mainnet.possible_ticks(661_647, 396_988_200));
    assert!(!mainnet.possible_ticks(661_647, 396_988_201));
    assert!(!mainnet.possible_ticks(661_648, 396_988_200));
    assert!(mainnet.possible_ticks(661_648, 396_988_201));
    assert!(mainnet.possible_ticks(661_648, 396_988_800));
    assert!(!mainnet.possible_ticks(661_648, 396_988_801));
}

/// Chipnet includes block 300,001, dated more than 20 minutes after its
/// parent, which must carry the proof-of-work limit's nBits.
#[test]
fn real_chipnet_children_pass_the_exact_check_including_a_minimum_difficulty_block() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let mut minimum_difficulty = 0;
    for (parent_height, parent_hex, child_hex) in CHIPNET_PAIRS {
        let parent = known(parent_height, parent_hex);
        let child = header(child_hex);
        // The anchor-era blocks are at the limit by ASERT itself; count the
        // ones the 20-minute rule puts there.
        if child.time > parent.header.time + parent.tick_info().min_difficulty_gap() {
            assert_eq!(child.bits.to_consensus(), BCH_POW_LIMIT_BITS);
            minimum_difficulty += 1;
        }
        rules
            .check(&child, &parent, no_ancestors, now_for(&child))
            .unwrap();
    }
    assert_eq!(minimum_difficulty, 1);
}

/// A header with the band check's tolerance but not the exact nBits fails:
/// with its parent known, nothing but the required nBits is allowed.
#[test]
fn a_header_one_step_off_the_required_bits_fails() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    let (parent_height, parent_hex, child_hex) = MAINNET_PAIRS[2];
    let parent = known(parent_height, parent_hex);
    let mut child = header(child_hex);
    child.bits = CompactTarget::from_consensus(child.bits.to_consensus() + 1);
    let error = rules
        .check(&child, &parent, no_ancestors, now_for(&child))
        .unwrap_err();
    assert!(matches!(error, BchHeaderError::Bits { .. }), "{error}");
}

/// On chipnet a block within 20 minutes of its parent may not take the
/// minimum difficulty.
#[test]
fn a_test_network_block_within_twenty_minutes_may_not_use_the_limit() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let (parent_height, parent_hex, child_hex) = CHIPNET_PAIRS[2];
    let parent = known(parent_height, parent_hex);
    let mut child = header(child_hex);
    assert!(child.time <= parent.header.time + parent.tick_info().min_difficulty_gap());
    child.bits = CompactTarget::from_consensus(BCH_POW_LIMIT_BITS);
    let error = rules
        .check(&child, &parent, no_ancestors, now_for(&child))
        .unwrap_err();
    assert!(matches!(error, BchHeaderError::Bits { .. }), "{error}");
}

/// The minimum-difficulty gap is strict, on ten-minute and one-minute
/// blocks alike: a chipnet block dated exactly twice its parent's next
/// interval after it needs ASERT's nBits, and one a second later takes the
/// limit.
#[test]
fn the_minimum_difficulty_gap_is_strict() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let times: HashMap<u32, u32> = chipnet_times_around_activation().into_iter().collect();
    let limit = Some(CompactTarget::from_consensus(BCH_POW_LIMIT_BITS));
    for (height, gap) in [(332_442, 1_200), (332_455, 120)] {
        let tick_info = rules.tick_schedule().tick_info(height);
        assert_eq!(tick_info.min_difficulty_gap(), gap, "block {height}");
        let parent = KnownBchHeader {
            height,
            header: linked_headers(
                BlockHash::all_zeros(),
                &[(times[&height], 0x1a21_8c7e)],
                0x22,
            )[0],
            ticks: tick_info.ticks,
            next_interval: tick_info.next_interval,
        };
        let asert = BchAsert::CHIPNET.next_bits(tick_info, parent.header.time);
        assert_ne!(asert, limit, "block {height}");
        let time = parent.header.time;
        assert_eq!(rules.required_bits(&parent, time + gap), asert);
        assert_eq!(rules.required_bits(&parent, time + gap + 1), limit);
    }
}

/// Real chipnet block 300,000 carries ASERT's nBits within 20 minutes of its
/// parent: they are marked valid up to the mark, which the block is within.
#[test]
fn a_real_chipnet_block_with_asert_bits_is_within_its_mark() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let (parent_height, parent_hex, child_hex) = CHIPNET_PAIRS[4];
    let parent = known(parent_height, parent_hex);
    let child = header(child_hex);
    let mark = parent.header.time + 1_200;
    assert_eq!(
        rules.min_difficulty_mark(&parent, child.bits),
        Some(MinDifficultyMark::Until(mark))
    );
    assert!(MinDifficultyMark::Until(mark).allows(child.time));
}

/// Real chipnet block 300,001, dated more than 20 minutes after its parent,
/// carries the limit's nBits: they are marked valid only after the mark.
#[test]
fn a_real_chipnet_minimum_difficulty_block_is_after_its_mark() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let (parent_height, parent_hex, child_hex) = CHIPNET_PAIRS[5];
    let parent = known(parent_height, parent_hex);
    let child = header(child_hex);
    assert_eq!(child.bits.to_consensus(), BCH_POW_LIMIT_BITS);
    let mark = parent.header.time + 1_200;
    assert_eq!(
        rules.min_difficulty_mark(&parent, child.bits),
        Some(MinDifficultyMark::After(mark))
    );
    assert!(MinDifficultyMark::After(mark).allows(child.time));
}

/// On a one-minute chipnet parent the mark is two minutes on. ASERT's nBits
/// are allowed at the mark and not a second later, the limit's the other
/// way round, exactly as `required_bits` decides them.
#[test]
fn a_one_minute_chipnet_parents_mark_is_two_minutes_on() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let times: HashMap<u32, u32> = chipnet_times_around_activation().into_iter().collect();
    let tick_info = rules.tick_schedule().tick_info(332_455);
    let parent = KnownBchHeader {
        height: 332_455,
        header: linked_headers(
            BlockHash::all_zeros(),
            &[(times[&332_455], 0x1a21_8c7e)],
            0x22,
        )[0],
        ticks: tick_info.ticks,
        next_interval: tick_info.next_interval,
    };
    let mark = parent.header.time + 120;
    let asert = rules.required_bits(&parent, mark).unwrap();
    let limit = CompactTarget::from_consensus(BCH_POW_LIMIT_BITS);
    assert_eq!(rules.required_bits(&parent, mark + 1), Some(limit));

    let until = rules.min_difficulty_mark(&parent, asert).unwrap();
    assert_eq!(until, MinDifficultyMark::Until(mark));
    assert!(until.allows(mark));
    assert!(!until.allows(mark + 1));

    let after = rules.min_difficulty_mark(&parent, limit).unwrap();
    assert_eq!(after, MinDifficultyMark::After(mark));
    assert!(!after.allows(mark));
    assert!(after.allows(mark + 1));
}

/// A job's time moves to the nearest one its nBits allow: back to the mark
/// for ASERT's, on to the second after it for the limit's.
#[test]
fn a_time_moves_to_the_nearest_one_the_mark_allows() {
    assert_eq!(MinDifficultyMark::Until(1_000).nearest_allowed(990), 990);
    assert_eq!(
        MinDifficultyMark::Until(1_000).nearest_allowed(1_005),
        1_000
    );
    assert_eq!(
        MinDifficultyMark::After(1_000).nearest_allowed(1_000),
        1_001
    );
    assert_eq!(
        MinDifficultyMark::After(1_000).nearest_allowed(1_010),
        1_010
    );
}

/// Chipnet nBits that are neither ASERT's nor the limit's have no mark.
#[test]
fn chipnet_bits_that_are_neither_have_no_mark() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let (parent_height, parent_hex, child_hex) = CHIPNET_PAIRS[4];
    let parent = known(parent_height, parent_hex);
    let other = CompactTarget::from_consensus(header(child_hex).bits.to_consensus() + 1);
    assert_eq!(rules.min_difficulty_mark(&parent, other), None);
}

/// Mainnet has no minimum-difficulty rule, so its nBits have no mark and a
/// job on it is never bounded.
#[test]
fn mainnet_bits_have_no_minimum_difficulty_mark() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    let (parent_height, parent_hex, child_hex) = MAINNET_PAIRS[4];
    let parent = known(parent_height, parent_hex);
    assert_eq!(
        rules.min_difficulty_mark(&parent, header(child_hex).bits),
        None
    );
}

/// Regtest never retargets, and scalenet's nBits are not checked here: no
/// mark on either.
#[test]
fn regtest_and_scalenet_bits_have_no_minimum_difficulty_mark() {
    let parent = known(10, MAINNET_PAIRS[0].1);
    let limit = CompactTarget::from_consensus(BCH_POW_LIMIT_BITS);
    let regtest = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    assert_eq!(
        regtest.min_difficulty_mark(&parent, parent.header.bits),
        None
    );
    assert_eq!(regtest.min_difficulty_mark(&parent, limit), None);
    let scalenet = BchHeaderRules::for_network(BitcoinCashNetwork::Scalenet);
    assert_eq!(scalenet.min_difficulty_mark(&parent, limit), None);
}

/// Mainnet never allows the minimum difficulty, whatever the gap.
#[test]
fn mainnet_requires_asert_bits_even_after_a_long_gap() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    let (parent_height, parent_hex, _) = MAINNET_PAIRS[4];
    let parent = known(parent_height, parent_hex);
    let late = parent.header.time + 3 * 60 * 60;
    assert_eq!(
        rules.required_bits(&parent, late),
        BchAsert::MAINNET.next_bits(parent.tick_info(), parent.header.time)
    );
}

#[test]
fn a_header_on_another_parent_fails() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    let (parent_height, parent_hex, _) = MAINNET_PAIRS[0];
    let (_, _, unrelated_hex) = MAINNET_PAIRS[3];
    let parent = known(parent_height, parent_hex);
    let unrelated = header(unrelated_hex);
    let error = rules
        .check(&unrelated, &parent, no_ancestors, now_for(&unrelated))
        .unwrap_err();
    assert!(matches!(error, BchHeaderError::NotChild { .. }), "{error}");
}

/// A header whose hash misses its own target fails, even with the right
/// nBits: changing the nonce keeps everything else.
#[test]
fn a_header_without_its_proof_of_work_fails() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    let (parent_height, parent_hex, child_hex) = MAINNET_PAIRS[1];
    let parent = known(parent_height, parent_hex);
    let mut child = header(child_hex);
    child.nonce = child.nonce.wrapping_add(1);
    let error = rules
        .check(&child, &parent, no_ancestors, now_for(&child))
        .unwrap_err();
    assert!(matches!(error, BchHeaderError::ProofOfWork(_)), "{error}");
}

/// BCHN's two-hour future limit: one second past it fails, at it passes.
#[test]
fn a_header_more_than_two_hours_ahead_of_the_clock_fails() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    let (parent_height, parent_hex, child_hex) = MAINNET_PAIRS[5];
    let parent = known(parent_height, parent_hex);
    let child = header(child_hex);
    let at_the_limit = child.time - MAX_FUTURE_BLOCK_TIME;
    rules
        .check(&child, &parent, no_ancestors, at_the_limit)
        .unwrap();
    let error = rules
        .check(&child, &parent, no_ancestors, at_the_limit - 1)
        .unwrap_err();
    assert!(
        matches!(error, BchHeaderError::TooFarAhead { .. }),
        "{error}"
    );
}

/// Regtest never retargets: the child repeats its parent's nBits.
#[test]
fn regtest_requires_the_parents_bits() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    let parent = known(10, MAINNET_PAIRS[0].1);
    assert_eq!(
        rules.required_bits(&parent, parent.header.time + 600),
        Some(parent.header.bits)
    );
}

/// BCHN's regtest genesis block (`CRegTestParams`): nBits `0x207fffff`, a
/// target far above the other networks' proof-of-work limit.
fn regtest_genesis() -> Header {
    let genesis = Header {
        version: Version::ONE,
        prev_blockhash: BlockHash::all_zeros(),
        merkle_root: "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b"
            .parse()
            .unwrap(),
        time: 1_296_688_602,
        bits: CompactTarget::from_consensus(0x207f_ffff),
        nonce: 2,
    };
    assert_eq!(
        genesis.block_hash().to_string(),
        "0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206"
    );
    genesis
}

/// A regtest block on `parent` with real proof of work at regtest's nBits.
fn mined_regtest_child(parent: &Header) -> Header {
    let mut child = Header {
        version: Version::from_consensus(0x2000_0000),
        prev_blockhash: parent.block_hash(),
        merkle_root: TxMerkleNode::from_byte_array([7; 32]),
        time: parent.time + 600,
        bits: parent.bits,
        nonce: 0,
    };
    while !Target::from_compact(child.bits).is_met_by(child.block_hash()) {
        child.nonce += 1;
    }
    child
}

/// A regtest block a peer relays passes the check at regtest's own
/// proof-of-work limit, as BCHN accepts it.
#[test]
fn a_regtest_header_at_regtest_bits_passes() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    let genesis = regtest_genesis();
    let child = mined_regtest_child(&genesis);
    let parent = ten_minute_header(0, genesis);
    let known = rules
        .check(&child, &parent, no_ancestors, now_for(&child))
        .unwrap();
    assert_eq!(known.height, 1);
    assert_eq!(known.header, child);
}

/// A regtest genesis parent whose next block is a one-minute block, as a
/// parent past CHIP-2025-03's activation has.
fn one_minute_parent(genesis: Header) -> KnownBchHeader {
    KnownBchHeader {
        next_interval: 60,
        ..ten_minute_header(0, genesis)
    }
}

/// Under CHIP-2025-03 a block on a parent with a one-minute next interval
/// may be dated at most twelve minutes ahead of the clock: at the limit it
/// passes, one second past it fails.
#[test]
fn under_faster_blocks_a_header_may_be_twelve_minutes_ahead() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    let genesis = regtest_genesis();
    let child = mined_regtest_child(&genesis);
    let parent = one_minute_parent(genesis);
    let at_the_limit = child.time - 720;
    rules
        .check(&child, &parent, no_ancestors, at_the_limit)
        .unwrap();
    let error = rules
        .check(&child, &parent, no_ancestors, at_the_limit - 1)
        .unwrap_err();
    assert!(
        matches!(error, BchHeaderError::TooFarAhead { max_time, .. } if max_time == i64::from(child.time) - 1),
        "{error}"
    );
    // The same header on a ten-minute parent may be two hours ahead.
    rules
        .check(
            &child,
            &ten_minute_header(0, genesis),
            no_ancestors,
            at_the_limit - 1,
        )
        .unwrap();
}

/// While the parent's median time past is more than twelve minutes ahead of
/// the clock, a block may be dated one second past it, up to two hours
/// ahead: the transition floor of CHIP-2025-03.
#[test]
fn the_transition_floor_follows_the_parents_median_time_past() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Regtest);
    let genesis = regtest_genesis();
    let parent = one_minute_parent(genesis);
    let median = i64::from(genesis.time);
    // The parent's median time past is 721 seconds ahead: one past it.
    let now = genesis.time - 721;
    assert_eq!(rules.max_time_on(&parent, no_ancestors, now), median + 1);
    // 720 seconds ahead is not past twelve minutes: twelve minutes.
    let now = genesis.time - 720;
    assert_eq!(
        rules.max_time_on(&parent, no_ancestors, now),
        i64::from(now) + 720
    );
    // Far ahead, the floor stops at two hours.
    let now = genesis.time - 9_000;
    assert_eq!(
        rules.max_time_on(&parent, no_ancestors, now),
        i64::from(now) + 7_200
    );
    // Before CHIP-2025-03 it is two hours, whatever the median.
    assert_eq!(
        rules.max_time_on(&ten_minute_header(0, genesis), no_ancestors, now),
        i64::from(now) + 7_200
    );
}

/// Every other network keeps the mainnet limit: the same regtest block
/// fails its proof-of-work check there, as `0x207fffff` is easier than
/// `0x1d00ffff`.
#[test]
fn a_regtest_header_fails_every_other_networks_limit() {
    let child = mined_regtest_child(&regtest_genesis());
    assert!(meets_own_bits(&child, regtest_pow_limit()));
    assert!(!meets_own_bits(&child, bch_pow_limit()));
    for network in [
        BitcoinCashNetwork::Mainnet,
        BitcoinCashNetwork::Chipnet,
        BitcoinCashNetwork::Scalenet,
    ] {
        assert_eq!(
            BchHeaderRules::for_network(network).pow_limit,
            bch_pow_limit(),
            "{network:?}"
        );
    }
}

/// The window's nBits is the child's required nBits, except that a late
/// test network child does not drop it to the limit.
#[test]
fn sizing_bits_are_the_asert_bits_whatever_the_paying_blocks_time() {
    let chipnet = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let mut late = 0;
    for (parent_height, parent_hex, child_hex) in CHIPNET_PAIRS {
        let parent = known(parent_height, parent_hex);
        let child = header(child_hex);
        let asert = BchAsert::for_network(BitcoinCashNetwork::Chipnet)
            .unwrap()
            .next_bits(parent.tick_info(), parent.header.time);
        assert_eq!(chipnet.sizing_bits(&parent), asert);
        if child.time > parent.header.time + parent.tick_info().min_difficulty_gap() {
            assert_ne!(chipnet.sizing_bits(&parent), Some(child.bits));
            late += 1;
        } else {
            assert_eq!(chipnet.sizing_bits(&parent), Some(child.bits));
        }
    }
    assert_eq!(late, 1);
    let mainnet = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    for (parent_height, parent_hex, child_hex) in MAINNET_PAIRS {
        let parent = known(parent_height, parent_hex);
        assert_eq!(mainnet.sizing_bits(&parent), Some(header(child_hex).bits));
    }
}

/// Regtest sizes by the parent's nBits; scalenet, unchecked, by none.
#[test]
fn sizing_bits_follow_the_network_bits_rule() {
    let parent = known(10, MAINNET_PAIRS[0].1);
    assert_eq!(
        BchHeaderRules::for_network(BitcoinCashNetwork::Regtest).sizing_bits(&parent),
        Some(parent.header.bits)
    );
    assert_eq!(
        BchHeaderRules::for_network(BitcoinCashNetwork::Scalenet).sizing_bits(&parent),
        None
    );
}

/// A known header's encoding carries its ticks and next interval, so a
/// restart keeps them, and a stored entry with ticks or an interval the CHIP
/// does not allow is refused.
#[test]
fn a_known_header_round_trips_its_encoding() {
    let parent = KnownBchHeader {
        ticks: 199_470_060,
        next_interval: 60,
        ..known(MAINNET_PAIRS[6].0, MAINNET_PAIRS[6].1)
    };
    let bytes = serialize(&parent);
    assert_eq!(bytes.len(), 100);
    assert_eq!(deserialize::<KnownBchHeader>(&bytes).unwrap(), parent);
    let refused = serialize(&KnownBchHeader {
        next_interval: 7,
        ..parent
    });
    assert!(deserialize::<KnownBchHeader>(&refused).is_err());
    let negative = serialize(&KnownBchHeader {
        ticks: -1,
        ..parent
    });
    assert!(deserialize::<KnownBchHeader>(&negative).is_err());
}

/// Synthetic linked headers with the given `(time, bits)`, each on the one
/// before, the first on `prev`. `tag` changes every merkle root, for a
/// competing branch. They carry no real proof of work.
fn linked_headers(prev: BlockHash, blocks: &[(u32, u32)], tag: u8) -> Vec<Header> {
    let mut headers: Vec<Header> = Vec::with_capacity(blocks.len());
    for (index, (time, bits)) in blocks.iter().enumerate() {
        let mut root = [tag; 32];
        root[..8].copy_from_slice(&(index as u64).to_le_bytes());
        headers.push(Header {
            version: Version::from_consensus(0x2000_0000),
            prev_blockhash: headers.last().map_or(prev, Header::block_hash),
            merkle_root: TxMerkleNode::from_byte_array(root),
            time: *time,
            bits: CompactTarget::from_consensus(*bits),
            nonce: 0,
        });
    }
    headers
}

/// The headers a node knows, by hash, as its store holds them.
#[derive(Default)]
struct Known(HashMap<BlockHash, KnownBchHeader>);

impl Known {
    fn lookup(&self) -> impl Fn(&BlockHash) -> Option<KnownBchHeader> + '_ {
        |hash| self.0.get(hash).copied()
    }

    /// Learn `headers` in order on `parent` as a node does on arrival, and
    /// return them as known.
    fn learn(
        &mut self,
        rules: &BchHeaderRules,
        parent: KnownBchHeader,
        headers: &[Header],
    ) -> Vec<KnownBchHeader> {
        let mut parent = parent;
        let mut learned = Vec::with_capacity(headers.len());
        for header in headers {
            let known = rules.known_on(*header, &parent, self.lookup()).unwrap();
            self.0.insert(known.block_hash(), known);
            learned.push(known);
            parent = known;
        }
        learned
    }
}

/// The header at `height` in `branch`.
fn at(branch: &[KnownBchHeader], height: u32) -> KnownBchHeader {
    *branch.iter().find(|known| known.height == height).unwrap()
}

/// Real chipnet blocks 332,429 to 332,460 (heights, times and nBits; no
/// real hashes, so the headers carry no proof of work), learned in order on
/// a new store whose oldest header, 332,429, takes the pins' ticks. Each
/// header gets the ticks and next interval Knuth reports (332,450: ticks
/// 199,470,000 and a next block of 60; 332,451: 199,470,060), and from
/// 332,440 on the nBits Bitcoin Cash requires on each known parent is the
/// block's real nBits, the minimum-difficulty blocks included. The full
/// check passes everything but proof of work.
#[test]
fn chipnets_headers_around_the_activation_get_knuths_ticks_and_bits() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let real_bits: HashMap<u32, u32> = CHIPNET_AROUND_ACTIVATION
        .iter()
        .map(|(height, _, bits)| (*height, *bits))
        .collect();
    let blocks: Vec<(u32, u32)> = chipnet_times_around_activation()
        .iter()
        .map(|(height, time)| (*time, real_bits.get(height).copied().unwrap_or(0x1a21_8c7e)))
        .collect();
    let headers = linked_headers(BlockHash::all_zeros(), &blocks, 0x11);
    let tick_info = rules.tick_schedule().tick_info(332_429);
    let oldest = KnownBchHeader {
        height: 332_429,
        header: headers[0],
        ticks: tick_info.ticks,
        next_interval: tick_info.next_interval,
    };
    let mut known = Known::default();
    known.0.insert(oldest.block_hash(), oldest);
    let learned = known.learn(&rules, oldest, &headers[1..]);
    assert_eq!(at(&learned, 332_449).ticks, 199_469_400);
    assert_eq!(at(&learned, 332_449).next_interval, 600);
    assert_eq!(at(&learned, 332_450).ticks, 199_470_000);
    assert_eq!(at(&learned, 332_450).next_interval, 60);
    assert_eq!(at(&learned, 332_451).ticks, 199_470_060);
    assert_eq!(at(&learned, 332_451).next_interval, 60);
    assert_eq!(at(&learned, 332_460).ticks, 199_470_600);
    // Every header's values are the pins' too.
    for known in &learned {
        assert_eq!(
            known.tick_info(),
            rules.tick_schedule().tick_info(known.height),
            "block {}",
            known.height
        );
    }
    let mut minimum_difficulty = Vec::with_capacity(4);
    for pair in learned.windows(2).filter(|pair| pair[1].height >= 332_440) {
        let [parent, child] = pair else {
            unreachable!()
        };
        assert_eq!(
            rules.required_bits(parent, child.header.time),
            Some(child.header.bits),
            "block {}",
            child.height
        );
        if child.header.bits.to_consensus() == BCH_POW_LIMIT_BITS {
            minimum_difficulty.push(child.height);
        }
        let error = rules
            .check(
                &child.header,
                parent,
                known.lookup(),
                now_for(&child.header),
            )
            .unwrap_err();
        assert!(
            matches!(error, BchHeaderError::ProofOfWork(_)),
            "block {}: {error}",
            child.height
        );
    }
    assert_eq!(minimum_difficulty, [332_441, 332_445, 332_451, 332_454]);
}

/// The height of the first block in `chain` whose own median time past,
/// over it and its ten ancestors in `times` (oldest first, aligned with
/// `chain`), reaches `activation_time`.
fn first_reaching(chain: &[KnownBchHeader], times: &[u32], activation_time: i64) -> Option<u32> {
    (10..times.len())
        .find(|&index| median_time_past(&times[index - 10..=index]).unwrap() >= activation_time)
        .map(|index| chain[index].height)
}

/// Two branches off chipnet block 332,444: the real one, whose median time
/// past reaches the activation time at 332,450, and one dated slower, which
/// reaches it at a later block. A node that knows both gives each block the
/// next interval its own branch's median time past decides: at 332,450 the
/// real branch's next block is 60 ticks and the slow branch's 600, and the
/// slow branch switches at its own block. A reorg from one onto the other
/// needs nothing learned again.
#[test]
fn a_reorg_across_the_activation_follows_each_branchs_median_time_past() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Chipnet);
    let activation_time = 1_794_744_000;
    let times = chipnet_times_around_activation();
    // The shared chain, 332,429 to 332,444.
    let shared: Vec<(u32, u32)> = times[..16]
        .iter()
        .map(|(_, time)| (*time, 0x1a21_8c7e))
        .collect();
    let shared_headers = linked_headers(BlockHash::all_zeros(), &shared, 0x22);
    let oldest = ten_minute_header(332_429, shared_headers[0]);
    let mut known = Known::default();
    known.0.insert(oldest.block_hash(), oldest);
    let mut shared_known = vec![oldest];
    shared_known.extend(known.learn(&rules, oldest, &shared_headers[1..]));
    let fork = *shared_known.last().unwrap();
    assert_eq!(fork.height, 332_444);

    // The real branch, 332,445 to 332,460.
    let real: Vec<(u32, u32)> = times[16..]
        .iter()
        .map(|(_, time)| (*time, 0x1a21_8c7e))
        .collect();
    let real_branch = known.learn(
        &rules,
        fork,
        &linked_headers(fork.block_hash(), &real, 0x33),
    );
    // The slow branch: blocks 20 seconds apart from just after 332,444, so
    // its median time past stays below the activation time until its later
    // blocks, dated past it, outnumber the rest.
    let slow: Vec<(u32, u32)> = (0..16)
        .map(|index| {
            let time = if index < 8 {
                1_794_743_310 + 20 * index
            } else {
                1_794_750_000 + 60 * index
            };
            (time, 0x1a21_8c7e)
        })
        .collect();
    let slow_branch = known.learn(
        &rules,
        fork,
        &linked_headers(fork.block_hash(), &slow, 0x44),
    );

    let chain_of = |branch: &[KnownBchHeader]| -> (Vec<KnownBchHeader>, Vec<u32>) {
        let mut chain = shared_known.clone();
        chain.extend_from_slice(branch);
        let times = chain.iter().map(|known| known.header.time).collect();
        (chain, times)
    };
    let (real_chain, real_times) = chain_of(&real_branch);
    let (slow_chain, slow_times) = chain_of(&slow_branch);
    let real_switch = first_reaching(&real_chain, &real_times, activation_time).unwrap();
    let slow_switch = first_reaching(&slow_chain, &slow_times, activation_time).unwrap();
    assert_eq!(real_switch, 332_450);
    assert!(slow_switch > 332_450, "{slow_switch}");

    for (branch, switch) in [(&real_branch, real_switch), (&slow_branch, slow_switch)] {
        for known in branch {
            let expected = if known.height >= switch { 60 } else { 600 };
            assert_eq!(known.next_interval, expected, "block {}", known.height);
        }
    }
    assert_eq!(at(&real_branch, 332_450).next_interval, 60);
    assert_eq!(at(&slow_branch, 332_450).next_interval, 600);
    // The ticks part from the switch on: the slow branch's blocks are still
    // ten minutes.
    assert_eq!(at(&real_branch, 332_452).ticks, 199_470_120);
    assert_eq!(at(&slow_branch, 332_452).ticks, 332_452 * 600);
    // So the nBits each branch requires after the same height differ, each
    // ASERT on its own branch's ticks and interval.
    let real_parent = at(&real_branch, 332_451);
    let slow_parent = at(&slow_branch, 332_451);
    assert_eq!(
        rules.sizing_bits(&real_parent),
        BchAsert::CHIPNET.next_bits(
            TickInfo {
                ticks: 199_470_060,
                next_interval: 60,
            },
            real_parent.header.time
        )
    );
    assert_eq!(
        rules.sizing_bits(&slow_parent),
        BchAsert::CHIPNET.next_bits(
            TickInfo {
                ticks: 332_451 * 600,
                next_interval: 600,
            },
            slow_parent.header.time
        )
    );
    assert_ne!(
        rules.sizing_bits(&real_parent),
        rules.sizing_bits(&slow_parent)
    );
    // Knowing both branches changes neither: each header was worked out
    // from its own ancestors.
    for known_header in real_branch.iter().chain(&slow_branch) {
        assert_eq!(known.0[&known_header.block_hash()], *known_header);
    }
}

/// Mainnet has no block pinned: a chain whose median time past crosses
/// 2027-05-15 12:00 UTC switches to one-minute blocks by itself at the block
/// that crosses it, and the nBits required after that block are for a block
/// ten times as frequent, where the pins still say ten minutes.
#[test]
fn mainnet_switches_by_itself_where_median_time_past_crosses() {
    let rules = BchHeaderRules::for_network(BitcoinCashNetwork::Mainnet);
    let activation_time: u32 = 1_810_382_400;
    // Blocks 600 seconds apart from 15 intervals before the activation time:
    // the block at index i has median time past `first + 600 * (i - 5)`,
    // which reaches the activation time at index 20.
    let first = activation_time - 600 * 15;
    let blocks: Vec<(u32, u32)> = (0..40)
        .map(|index| (first + 600 * index, 0x1802_8000))
        .collect();
    let headers = linked_headers(BlockHash::all_zeros(), &blocks, 0x55);
    let oldest = ten_minute_header(999_990, headers[0]);
    let mut known = Known::default();
    known.0.insert(oldest.block_hash(), oldest);
    let mut chain = vec![oldest];
    chain.extend(known.learn(&rules, oldest, &headers[1..]));
    let activation = chain[20];
    assert_eq!(activation.height, 1_000_010);
    let window: Vec<u32> = blocks[10..=20].iter().map(|(time, _)| *time).collect();
    assert_eq!(median_time_past(&window), Some(i64::from(activation_time)));
    for known in &chain {
        let expected = if known.height >= activation.height {
            60
        } else {
            600
        };
        assert_eq!(known.next_interval, expected, "block {}", known.height);
        // The pins have no mainnet switch.
        assert_eq!(rules.tick_schedule().interval_after(known.height), 600);
    }
    assert_eq!(activation.ticks, 1_000_010 * 600);
    assert_eq!(chain[21].ticks, 1_000_010 * 600 + 60);
    assert_eq!(chain[39].ticks, 1_000_010 * 600 + 19 * 60);
    let asert = BchAsert::MAINNET;
    let ten_minutes = asert
        .next_target(
            TickInfo {
                ticks: activation.ticks,
                next_interval: 600,
            },
            activation.header.time,
        )
        .unwrap();
    assert_eq!(
        rules.required_bits(&activation, activation.header.time + 60),
        Some(get_compact(ten_minutes * U256::from(10u64)))
    );
    assert_ne!(
        rules.required_bits(&activation, activation.header.time + 60),
        asert.next_bits(
            asert.tick_schedule.tick_info(activation.height),
            activation.header.time
        )
    );
}
