// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

/// Published honest shares on `parent`, one for each hash.
fn honest_children(tree: &mut ShareTree, parent: u32, hashes: &[u64]) -> Vec<u32> {
    hashes
        .iter()
        .map(|&hash| tree.add(parent, Owner::Honest, &[], hash, true))
        .collect()
}

#[test]
fn uncle_work_counts_only_under_the_share_chain_rules() {
    [
        (Rules::Bitcoin, 2),
        (Rules::UnclesPaid, 2),
        (Rules::ShareChain, 3),
        (Rules::SiblingUncles, 3),
    ]
    .into_iter()
    .for_each(|(rules, expected)| {
        let mut tree = ShareTree::new(rules);
        let siblings = honest_children(&mut tree, GENESIS, &[1, 2]);
        let nephew = tree.add(siblings[0], Owner::Honest, &[siblings[1]], 3, true);
        assert_eq!(tree.chain_work(nephew), expected, "{}", rules.name());
    });
}

#[test]
fn honest_uncles_are_siblings_of_the_three_nearest_ancestors() {
    let mut tree = ShareTree::new(Rules::ShareChain);
    let first = honest_children(&mut tree, GENESIS, &[10]);
    let second = honest_children(&mut tree, first[0], &[20, 21]);
    // An orphaned branch: its first share is a sibling on the chain, its
    // second share's parent is off the chain.
    let orphan_child = tree.add(second[1], Owner::Honest, &[], 30, true);
    let third = tree.add(second[0], Owner::Honest, &[], 31, true);
    let uncles = tree.honest_uncles(third);
    assert_eq!(uncles, vec![second[1]]);
    assert!(!uncles.contains(&orphan_child));
    // The attacker's rule is validation's: any share at the right height.
    let attacker = tree.attacker_uncles(third, Naming::AnyHonest, GENESIS);
    assert!(attacker.contains(&orphan_child));
    assert!(attacker.contains(&second[1]));
}

#[test]
fn an_uncle_is_named_once_on_a_chain() {
    let mut tree = ShareTree::new(Rules::ShareChain);
    let first = honest_children(&mut tree, GENESIS, &[1, 2]);
    let nephew = tree.add(first[0], Owner::Honest, &[first[1]], 3, true);
    assert!(tree.honest_uncles(nephew).is_empty());
    assert!(
        tree.attacker_uncles(nephew, Naming::AnyHonest, GENESIS)
            .is_empty()
    );
}

#[test]
fn honest_uncles_take_the_most_chain_work_then_the_lowest_hash() {
    let mut tree = ShareTree::new(Rules::ShareChain);
    let first = honest_children(&mut tree, GENESIS, &[1, 2]);
    let second = honest_children(&mut tree, first[0], &[50, 40, 30, 20]);
    // A sibling naming an uncle has more chain work than the others.
    let heavy = tree.add(first[0], Owner::Honest, &[first[1]], 60, true);
    let uncles = tree.honest_uncles(second[0]);
    assert_eq!(uncles, vec![heavy, second[3], second[2]]);
}

#[test]
fn unpublished_shares_are_never_uncles() {
    let mut tree = ShareTree::new(Rules::ShareChain);
    let first = honest_children(&mut tree, GENESIS, &[1]);
    let withheld = tree.add(GENESIS, Owner::Attacker, &[], 2, false);
    let base = tree.add(first[0], Owner::Honest, &[], 3, true);
    assert!(!tree.honest_uncles(base).contains(&withheld));
    assert!(
        !tree
            .attacker_uncles(base, Naming::AnyHonest, GENESIS)
            .contains(&withheld)
    );
}

#[test]
fn the_attacker_names_its_own_shares_before_honest_ones() {
    let mut tree = ShareTree::new(Rules::ShareChain);
    let first = honest_children(&mut tree, GENESIS, &[1, 2, 3]);
    let own = tree.add(GENESIS, Owner::Attacker, &[], 4, true);
    let base = tree.add(first[0], Owner::Honest, &[], 5, true);
    assert_eq!(
        tree.attacker_uncles(base, Naming::AnyHonest, GENESIS),
        vec![own, first[1], first[2]]
    );
    assert_eq!(tree.attacker_uncles(base, Naming::Own, GENESIS), vec![own]);
}

#[test]
fn racing_names_the_public_chain_but_not_its_strays() {
    let mut tree = ShareTree::new(Rules::ShareChain);
    let first = honest_children(&mut tree, GENESIS, &[1]);
    // The public chain runs through the first child of height 2; the other
    // is a stray, a sibling of nothing on the attacker's chain.
    let second = honest_children(&mut tree, first[0], &[2, 3]);
    let attacker_first = tree.add(GENESIS, Owner::Attacker, &[], 4, false);
    let attacker_second = tree.add(attacker_first, Owner::Attacker, &[], 5, false);
    assert_eq!(
        tree.attacker_uncles(attacker_second, Naming::Racing, second[0]),
        vec![first[0], second[0]]
    );
    assert_eq!(
        tree.attacker_uncles(attacker_second, Naming::AnyHonest, second[0]),
        vec![first[0], second[0], second[1]]
    );
}

#[test]
fn racing_also_names_honest_siblings_off_the_public_chain() {
    let mut tree = ShareTree::new(Rules::ShareChain);
    let first = honest_children(&mut tree, GENESIS, &[1, 2]);
    let attacker_first = tree.add(GENESIS, Owner::Attacker, &[], 3, false);
    let attacker_second = tree.add(attacker_first, Owner::Attacker, &[], 4, false);
    // The public tip is the first child; the second is only a sibling of
    // the attacker's first share.
    assert_eq!(
        tree.attacker_uncles(attacker_second, Naming::Racing, first[0]),
        first
    );
}

#[test]
fn sibling_uncles_leave_only_siblings_of_the_nearest_ancestors() {
    let mut tree = ShareTree::new(Rules::SiblingUncles);
    let first = honest_children(&mut tree, GENESIS, &[1]);
    let second = honest_children(&mut tree, first[0], &[2, 3]);
    let orphan = tree.add(GENESIS, Owner::Attacker, &[], 4, true);
    let orphan_child = tree.add(orphan, Owner::Attacker, &[], 5, true);
    let attacker_first = tree.add(GENESIS, Owner::Attacker, &[], 6, false);
    let attacker_second = tree.add(attacker_first, Owner::Attacker, &[], 7, false);
    // Of the shares in reach, only the first honest share and the first
    // orphan of the attacker are siblings of its chain.
    assert_eq!(
        tree.attacker_uncles(attacker_second, Naming::AnyHonest, second[0]),
        vec![orphan, first[0]]
    );
    assert_eq!(
        tree.attacker_uncles(attacker_second, Naming::Own, second[0]),
        vec![orphan]
    );
    assert!(
        !tree
            .attacker_uncles(attacker_second, Naming::AnyHonest, second[0])
            .contains(&orphan_child)
    );
}

#[test]
fn an_uncle_pays_nine_tenths_to_its_owner_and_a_tenth_to_the_nephew() {
    let mut tree = ShareTree::new(Rules::ShareChain);
    let honest = tree.add(GENESIS, Owner::Honest, &[], 1, true);
    let attacker = tree.add(GENESIS, Owner::Attacker, &[], 2, true);
    let nephew = tree.add(attacker, Owner::Attacker, &[honest], 3, true);
    let credit = tree.credit(nephew);
    assert!((credit.attacker - 2.1).abs() < 1e-12);
    assert!((credit.honest - 0.9).abs() < 1e-12);
    assert_eq!((credit.chain_shares, credit.uncles), (2, 1));
}

#[test]
fn eyal_and_sirer_put_the_threshold_at_a_third_and_a_quarter() {
    assert!((eyal_sirer_revenue(1.0 / 3.0, 0.0) - 1.0 / 3.0).abs() < 1e-12);
    assert!((eyal_sirer_revenue(0.25, 0.5) - 0.25).abs() < 1e-12);
}

#[test]
fn sm1_under_bitcoin_rules_matches_eyal_and_sirer() {
    let random = SimulationRandom::from_seed(7);
    [(0.40, 0.0), (0.30, 0.5), (0.25, 1.0)]
        .into_iter()
        .for_each(|(alpha, gamma)| {
            let outcome = run(
                Rules::Bitcoin,
                Plan::Withhold(Strategy::SM1),
                alpha,
                gamma,
                200_000,
                &random,
            );
            let expected = eyal_sirer_revenue(alpha, gamma);
            assert!(
                (outcome.attacker_revenue - expected).abs() < 0.01,
                "alpha {alpha} gamma {gamma}: {} against {expected}",
                outcome.attacker_revenue
            );
        });
}

#[test]
fn an_honest_attacker_earns_exactly_its_shares_without_latency() {
    let random = SimulationRandom::from_seed(3);
    Rules::ALL.into_iter().for_each(|rules| {
        let outcome = run(rules, Plan::Honest, 0.3, 0.5, 20_000, &random);
        assert!(outcome.gain().abs() < 1e-9, "{}", rules.name());
        assert!(outcome.unpaid.abs() < 1e-9, "{}", rules.name());
    });
}

#[test]
fn plans_of_a_cell_see_the_same_finders() {
    let random = SimulationRandom::from_seed(5);
    let honest = run(Rules::ShareChain, Plan::Honest, 0.2, 0.0, 5_000, &random);
    let withheld = run(
        Rules::ShareChain,
        Plan::Withhold(Strategy::SM1),
        0.2,
        0.0,
        5_000,
        &random,
    );
    assert_eq!(honest.attacker_found, withheld.attacker_found);
}

#[test]
fn every_rule_set_tries_honest_and_each_stubborn_variation() {
    assert_eq!(Plan::all(Rules::Bitcoin).len(), 21);
    assert_eq!(Plan::all(Rules::UnclesPaid).len(), 21);
    assert_eq!(Plan::all(Rules::ShareChain).len(), 61);
    assert_eq!(
        Plan::all(Rules::ShareChain)[1],
        Plan::Withhold(Strategy::SM1)
    );
}

#[test]
fn strategy_names_follow_nayak_et_al() {
    assert_eq!(Strategy::SM1.name(), "SM1");
    let stubborn = Strategy {
        lead_stubborn: true,
        equal_fork_stubborn: true,
        trail: 2,
        absorb: Absorb::WhenBehind,
    };
    assert_eq!(stubborn.name(), "LFT2, absorbs behind");
}

#[test]
fn the_tables_cover_every_rule_set_attacker_part_and_gamma() {
    let text = tables(1, 300);
    Rules::ALL.into_iter().for_each(|rules| {
        assert!(text.contains(&format!("### Best strategy: {}", rules.name())));
    });
    assert!(text.contains("| 45% |"));
    assert!(text.contains("gamma 0.5 formula"));
    assert!(text.contains("### Smallest attacker part where withholding gains more than 1.0%"));
    // Three rule sets in the threshold table, each with a cell per gamma.
    let threshold = text.rsplit("1.0%\n\n").next().expect("threshold table");
    assert_eq!(threshold.lines().count(), 2 + Rules::ALL.len());
}
