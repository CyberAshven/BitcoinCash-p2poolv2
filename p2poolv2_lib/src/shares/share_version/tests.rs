use super::*;
use bitcoin::CompactTarget;
use bitcoin::consensus::{deserialize, serialize};
use std::convert::Infallible;

/// A tally with `supporting` units of work desiring `version` and the rest
/// desiring `version - 1`.
fn tally(version: u32, supporting: u64, total: u64) -> VersionTally {
    let mut tally = VersionTally::default();
    let unit = Target::from_compact(CompactTarget::from_consensus(0x1d00_ffff)).to_work();
    for _ in 0..supporting {
        tally.add(version, unit);
    }
    for _ in supporting..total {
        tally.add(version - 1, unit);
    }
    tally
}

fn never<T>() -> Result<T, Infallible> {
    panic!("the vote span must not be tallied")
}

#[test]
fn share_version_encodes_in_eight_bytes_and_defaults_to_this_build() {
    assert_eq!(ShareVersion::default(), ShareVersion::CURRENT);
    assert_eq!(
        ShareVersion::CURRENT,
        ShareVersion {
            version: 1,
            desired_version: 4
        }
    );
    let share_version = ShareVersion {
        version: 1,
        desired_version: 0x0102_0304,
    };
    let bytes = serialize(&share_version);
    assert_eq!(bytes, [1, 0, 0, 0, 4, 3, 2, 1]);
    assert_eq!(deserialize::<ShareVersion>(&bytes).unwrap(), share_version);
}

/// A genesis share's hash names its share chain, so its version bytes stay
/// the same whatever this build implements.
#[test]
fn a_genesis_share_follows_and_desires_version_one() {
    assert_eq!(
        ShareVersion::GENESIS,
        ShareVersion {
            version: 1,
            desired_version: 1
        }
    );
}

/// Every rule stays when a later version adds one.
#[test]
fn every_version_from_4_on_carries_signed_lines() {
    let carries = |version| {
        ShareVersion {
            version,
            desired_version: version,
        }
        .carries_signed_lines()
    };
    assert!(!carries(BCH_SHARE_VERSION_4 - 1));
    assert!(carries(BCH_SHARE_VERSION_4));
    assert!(carries(BCH_SHARE_VERSION_4 + 1));
}

#[test]
fn the_vote_span_is_the_oldest_tenth_of_three_days() {
    assert_eq!(SHARE_VERSION_VOTE_DEPTH, 25_920);
    assert_eq!(SHARE_VERSION_VOTE_SPAN, 2_592);
}

#[test]
fn a_share_may_not_follow_an_unknown_version_or_desire_an_older_one() {
    assert_eq!(
        check_share_version_alone(ShareVersion {
            version: MAX_SUPPORTED_SHARE_VERSION + 1,
            desired_version: MAX_SUPPORTED_SHARE_VERSION + 1,
        }),
        Err(ShareVersionError::Unsupported {
            version: MAX_SUPPORTED_SHARE_VERSION + 1
        })
    );
    assert_eq!(
        check_share_version_alone(ShareVersion {
            version: 1,
            desired_version: 0,
        }),
        Err(ShareVersionError::DesiresOlder {
            version: 1,
            desired_version: 0
        })
    );
    // Desiring a version newer than this build knows is a vote, not an error.
    check_share_version_alone(ShareVersion {
        version: 1,
        desired_version: 7,
    })
    .unwrap();
}

#[test]
fn the_parent_version_is_followed_without_a_vote() {
    check_share_version(ShareVersion::CURRENT, 1, 0, never)
        .unwrap()
        .unwrap();
    check_share_version(ShareVersion::CURRENT, 1, 1_000_000, never)
        .unwrap()
        .unwrap();
}

#[test]
fn a_version_is_never_lowered() {
    assert_eq!(
        check_share_version(ShareVersion::CURRENT, 2, 1_000_000, never).unwrap(),
        Err(ShareVersionError::NotParentOrNext {
            version: 1,
            parent_version: 2
        })
    );
}

/// Version 0 never existed; it stands in for a parent two versions back.
#[test]
fn a_version_is_never_skipped() {
    let skipping = ShareVersion {
        version: 2,
        desired_version: 2,
    };
    assert_eq!(
        check_share_version(skipping, 0, 1_000_000, never).unwrap(),
        Err(ShareVersionError::NotParentOrNext {
            version: 2,
            parent_version: 0
        })
    );
}

#[test]
fn a_switch_needs_a_full_vote_depth_and_sixty_percent_of_the_span() {
    let switching = ShareVersion {
        version: 2,
        desired_version: 2,
    };
    assert_eq!(
        check_share_version(switching, 1, SHARE_VERSION_VOTE_DEPTH - 1, never).unwrap(),
        Err(ShareVersionError::SwitchWithoutHistory {
            parent_height: SHARE_VERSION_VOTE_DEPTH - 1
        })
    );
    assert_eq!(
        check_share_version(switching, 1, SHARE_VERSION_VOTE_DEPTH, || {
            Ok::<_, Infallible>(tally(2, 59, 100))
        })
        .unwrap(),
        Err(ShareVersionError::SwitchWithoutSupport { version: 2 })
    );
    check_share_version(switching, 1, SHARE_VERSION_VOTE_DEPTH, || {
        Ok::<_, Infallible>(tally(2, 60, 100))
    })
    .unwrap()
    .unwrap();
    // A store error while tallying is passed through.
    assert_eq!(
        check_share_version(switching, 1, SHARE_VERSION_VOTE_DEPTH, || Err(
            "read failed"
        )),
        Err("read failed")
    );
}

#[test]
fn a_node_switches_at_ninety_five_percent_of_the_span() {
    let stay = ShareVersion::CURRENT;
    assert_eq!(
        next_share_version(1, SHARE_VERSION_VOTE_DEPTH - 1, never).unwrap(),
        stay
    );
    assert_eq!(
        next_share_version(1, SHARE_VERSION_VOTE_DEPTH, || {
            Ok::<_, Infallible>(tally(2, 94, 100))
        })
        .unwrap(),
        stay
    );
    assert_eq!(
        next_share_version(1, SHARE_VERSION_VOTE_DEPTH, || {
            Ok::<_, Infallible>(tally(2, 95, 100))
        })
        .unwrap(),
        ShareVersion {
            version: 2,
            desired_version: 4
        }
    );
}

/// A desire for version 4 is one for versions 2 and 3 as well, so a chain at
/// version 1 whose miners all desire 4 switches three times, one version a
/// share.
#[test]
fn a_chain_passes_through_every_version_on_its_way_to_the_newest() {
    let all_desire_four = || Ok::<_, Infallible>(tally(4, 100, 100));
    let versions = [1, 2, 3].map(|parent_version| {
        next_share_version(parent_version, SHARE_VERSION_VOTE_DEPTH, all_desire_four)
            .unwrap()
            .version
    });
    assert_eq!(versions, [2, 3, 4]);
}

/// Work that desires version 2 only does not move a chain past it.
#[test]
fn a_chain_at_version_two_stays_while_its_miners_desire_no_more() {
    let next = next_share_version(2, SHARE_VERSION_VOTE_DEPTH, || {
        Ok::<_, Infallible>(tally(2, 100, 100))
    });
    assert_eq!(next.unwrap().version, 2);
}

/// This build implements no version past 4: a share on a version 4 parent
/// follows it, and no votes are counted.
#[test]
fn a_node_at_its_newest_version_stays_there_uncounted() {
    assert_eq!(
        next_share_version(MAX_SUPPORTED_SHARE_VERSION, 1_000_000, never).unwrap(),
        ShareVersion {
            version: 4,
            desired_version: 4
        }
    );
}

#[test]
fn tally_weighs_by_work_and_counts_newer_desires_as_support() {
    let mut weighted = VersionTally::default();
    let easy = Target::from_compact(CompactTarget::from_consensus(0x1d00_ffff)).to_work();
    let hard = Target::from_compact(CompactTarget::from_consensus(0x1c00_ffff)).to_work();
    // One hard share (256 times the work) desiring version 2 outweighs 200
    // easy shares desiring version 1.
    weighted.add(2, hard);
    for _ in 0..200 {
        weighted.add(1, easy);
    }
    assert!(weighted.supports(2, 55));
    assert!(!weighted.supports(2, 60));
    assert!(weighted.supports(1, 100));
    // A desire for version 3 supports version 2 too.
    let mut newer = VersionTally::default();
    newer.add(3, easy);
    assert!(newer.supports(2, 100));
    assert!(!VersionTally::default().supports(1, 0));
    // By share target.
    let mut by_bits = VersionTally::default();
    by_bits.add_share(
        ShareVersion::CURRENT,
        CompactTarget::from_consensus(0x1b38_4bd7),
    );
    assert!(by_bits.supports(1, 100));
}

#[test]
fn percent_desiring_rounds_down_at_each_side_of_a_boundary() {
    // 3 of 5 units: exactly 60%.
    assert_eq!(tally(2, 3, 5).percent_desiring(2), 60);
    // 59 of 100 and 60 of 100: one unit either side of the activation line.
    assert_eq!(tally(2, 59, 100).percent_desiring(2), 59);
    assert_eq!(tally(2, 60, 100).percent_desiring(2), 60);
    // 1 of 3 is 33.3...%, rounded down.
    assert_eq!(tally(2, 1, 3).percent_desiring(2), 33);
    assert_eq!(tally(2, 0, 4).percent_desiring(2), 0);
    assert_eq!(tally(2, 4, 4).percent_desiring(2), 100);
    // An empty tally supports nothing.
    assert_eq!(VersionTally::default().percent_desiring(1), 0);
}

#[test]
fn newest_desired_is_the_highest_version_any_share_desires() {
    assert_eq!(VersionTally::default().newest_desired(), None);
    assert_eq!(tally(2, 1, 3).newest_desired(), Some(2));
    assert_eq!(tally(2, 0, 3).newest_desired(), Some(1));
    let mut mixed = tally(2, 1, 3);
    mixed.add(5, Target::MAX.to_work());
    assert_eq!(mixed.newest_desired(), Some(5));
}
