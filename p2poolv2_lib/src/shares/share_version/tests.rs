use super::*;
use crate::test_utils::{NEWEST_SHARE_VERSION, SHARE_VERSION_BEFORE_NEWEST};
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
            desired_version: 1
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

/// With every vote behind it a share keeps its parent's version or takes the
/// next one: none is lowered and none is skipped, for every pair of versions
/// this build implements and the two beside them.
#[test]
fn a_version_is_its_parents_or_the_next_one() {
    let versions = 0..=MAX_SUPPORTED_SHARE_VERSION;
    let every_vote = || Ok::<_, Infallible>(tally(MAX_SUPPORTED_SHARE_VERSION, 1, 1));
    versions
        .flat_map(|version| {
            (0..=MAX_SUPPORTED_SHARE_VERSION + 1).map(move |parent| (version, parent))
        })
        .for_each(|(version, parent_version)| {
            let share_version = ShareVersion {
                version,
                desired_version: version,
            };
            let expected = if version == parent_version || version == parent_version + 1 {
                Ok(())
            } else {
                Err(ShareVersionError::NotParentOrNext {
                    version,
                    parent_version,
                })
            };
            assert_eq!(
                check_share_version(share_version, parent_version, 1_000_000, every_vote).unwrap(),
                expected,
                "version {version} on parent version {parent_version}"
            );
        });
}

#[test]
fn a_switch_needs_a_full_vote_depth_and_sixty_percent_of_the_span() {
    let switching = NEWEST_SHARE_VERSION;
    let parent_version = SHARE_VERSION_BEFORE_NEWEST;
    assert_eq!(
        check_share_version(
            switching,
            parent_version,
            SHARE_VERSION_VOTE_DEPTH - 1,
            never
        )
        .unwrap(),
        Err(ShareVersionError::SwitchWithoutHistory {
            parent_height: SHARE_VERSION_VOTE_DEPTH - 1
        })
    );
    assert_eq!(
        check_share_version(switching, parent_version, SHARE_VERSION_VOTE_DEPTH, || {
            Ok::<_, Infallible>(tally(switching.version, 59, 100))
        })
        .unwrap(),
        Err(ShareVersionError::SwitchWithoutSupport {
            version: switching.version
        })
    );
    check_share_version(switching, parent_version, SHARE_VERSION_VOTE_DEPTH, || {
        Ok::<_, Infallible>(tally(switching.version, 60, 100))
    })
    .unwrap()
    .unwrap();
    // A store error while tallying is passed through.
    assert_eq!(
        check_share_version(switching, parent_version, SHARE_VERSION_VOTE_DEPTH, || Err(
            "read failed"
        )),
        Err("read failed")
    );
}

#[test]
fn a_node_switches_at_ninety_five_percent_of_the_span() {
    let newest = MAX_SUPPORTED_SHARE_VERSION;
    let stay = ShareVersion {
        version: SHARE_VERSION_BEFORE_NEWEST,
        desired_version: newest,
    };
    assert_eq!(
        next_share_version(
            SHARE_VERSION_BEFORE_NEWEST,
            SHARE_VERSION_VOTE_DEPTH - 1,
            never
        )
        .unwrap(),
        stay
    );
    let next_with_votes = |votes| {
        next_share_version(
            SHARE_VERSION_BEFORE_NEWEST,
            SHARE_VERSION_VOTE_DEPTH,
            || Ok::<_, Infallible>(tally(newest, votes, 100)),
        )
        .unwrap()
    };
    assert_eq!(next_with_votes(94), stay);
    assert_eq!(next_with_votes(95), NEWEST_SHARE_VERSION);
}

/// A desire for a version this build does not know is one for every version
/// before it as well, so it moves the chain on by one version.
#[test]
fn a_vote_for_a_newer_version_carries_the_next_one() {
    let all_desire_newer = || Ok::<_, Infallible>(tally(MAX_SUPPORTED_SHARE_VERSION + 3, 1, 1));
    assert_eq!(
        next_share_version(
            SHARE_VERSION_BEFORE_NEWEST,
            SHARE_VERSION_VOTE_DEPTH,
            all_desire_newer
        )
        .unwrap(),
        NEWEST_SHARE_VERSION
    );
}

/// Work that desires the version a chain has does not move it past it.
#[test]
fn a_chain_stays_while_its_miners_desire_no_newer_version() {
    let next = next_share_version(
        SHARE_VERSION_BEFORE_NEWEST,
        SHARE_VERSION_VOTE_DEPTH,
        || Ok::<_, Infallible>(tally(MAX_SUPPORTED_SHARE_VERSION, 0, 100)),
    );
    assert_eq!(next.unwrap().version, SHARE_VERSION_BEFORE_NEWEST);
}

/// This build implements no version past its newest: a share on a parent of
/// that version follows it, and no votes are counted.
#[test]
fn a_node_at_its_newest_version_stays_there_uncounted() {
    assert_eq!(
        next_share_version(MAX_SUPPORTED_SHARE_VERSION, 1_000_000, never).unwrap(),
        NEWEST_SHARE_VERSION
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
