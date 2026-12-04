// SPDX-FileCopyrightText: 2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

/// A race of `attacker_shares` against `honest_shares` with nothing else
/// to track.
fn race(attacker_shares: u8, honest_shares: u8, fork: Fork) -> State {
    State {
        attacker_shares,
        honest_shares,
        fork,
        ..State::START
    }
}

#[test]
fn uncle_tenths_match_the_paid_fraction() {
    assert_eq!(
        f64::from(UNCLE_TENTHS) / f64::from(TENTHS),
        UNCLE_PAID_FRACTION
    );
}

#[test]
fn bitcoin_rules_keep_only_sapirshtein_states() {
    let model = Model::build(Rules::Bitcoin, 8);
    assert!(model.states.iter().all(|state| {
        state.pending == Pending::Nothing
            && !state.first_named
            && state.absorbed == 0
            && state.named == 0
    }));
    assert!(model.actions.iter().all(|&action| !action.absorbs()));
}

#[test]
fn sm1_under_bitcoin_rules_matches_eyal_and_sirer() {
    let model = Model::build(Rules::Bitcoin, 40);
    let policy = model.strategy_policy(Strategy::SM1);
    [(0.2, 0.0), (0.3, 0.5), (0.4, 1.0)]
        .into_iter()
        .for_each(|(alpha, gamma)| {
            let revenue = model.evaluate(alpha, gamma, &policy).revenue();
            let expected = eyal_sirer_revenue(alpha, gamma);
            assert!(
                (revenue - expected).abs() < 1e-6,
                "alpha {alpha} gamma {gamma}: {revenue} against {expected}"
            );
        });
}

#[test]
fn honest_mining_is_best_for_a_small_attacker() {
    let model = Model::build(Rules::Bitcoin, 20);
    let (earnings, _) = model.optimum(0.2, 0.0);
    assert!((earnings.revenue() - 0.2).abs() < 1e-8);
    assert!((earnings.paid - 1.0).abs() < 1e-8);
    assert!(!model.beats(0.2, 0.0, 0.0));
}

#[test]
fn the_optimum_matches_sapirshtein_et_al() {
    // Their table 2: 0.33705 at a third, where SM1 earns a third. Races of
    // 40 shares come within their rounding of their 95.
    let model = Model::build(Rules::Bitcoin, 40);
    let (earnings, _) = model.optimum(1.0 / 3.0, 0.0);
    assert!(
        (earnings.revenue() - 0.33705).abs() < 1e-5,
        "{}",
        earnings.revenue()
    );
}

#[test]
fn naming_the_race_s_honest_shares_adds_their_work() {
    let rules = Rules::ShareChain;
    let behind = race(2, 2, Fork::Relevant);
    // The attacker's third share reaches the first and second honest ones.
    assert_eq!(behind.absorbable(rules), 0b110);
    let ahead = behind.attacker_finds(rules, true);
    assert_eq!(ahead.absorbed, 2);
    assert_eq!(ahead.named, 0b11);
    assert_eq!(ahead.absorbable(rules), 0);
    assert_eq!(ahead.lead(rules), 3);
    // Taken whole, the chain pays each honest uncle nine tenths to honest
    // miners and a tenth to the attacker.
    assert_eq!(ahead.overriding_prefix(rules), Some(3));
    assert_eq!(ahead.tying_prefix(rules), None);
    let (reward, next) = ahead.attacker_wins(rules, 3);
    assert_eq!(
        reward,
        Reward {
            attacker: 32,
            honest: 18
        }
    );
    // The first honest share is named, so no honest share names it again.
    assert_eq!(next, State::START);
}

#[test]
fn naming_honest_uncles_changes_nothing_without_uncle_work() {
    let rules = Rules::UnclesPaid;
    let behind = race(2, 2, Fork::Relevant);
    assert!(!behind.actions(rules, 8).contains(&Action::WaitAbsorbing));
    assert!(
        behind
            .actions(Rules::ShareChain, 8)
            .contains(&Action::WaitAbsorbing)
    );
}

#[test]
fn a_lost_tie_pays_the_attacker_nine_tenths_of_its_first_share() {
    let rules = Rules::ShareChain;
    let lost = race(1, 1, Fork::Active).honest_finds(rules);
    assert!(lost.first_named);
    assert_eq!(lost.honest_work(rules), 3);
    let (reward, next) = lost.adopt(rules);
    assert_eq!(
        reward,
        Reward {
            attacker: 9,
            honest: 21
        }
    );
    assert_eq!(next, State::START);
}

#[test]
fn orphans_of_a_lost_race_stay_in_reach_by_depth() {
    let rules = Rules::ShareChain;
    let (reward, next) = race(2, 3, Fork::Relevant).adopt(rules);
    assert_eq!(
        reward,
        Reward {
            attacker: 0,
            honest: 30
        }
    );
    assert_eq!(
        next.pending,
        Pending::Attacker {
            depths: 0b110,
            honest_reach: Some(2)
        }
    );
    // The next honest share names the first of them, a sibling of its
    // chain; the attacker's next share names both.
    let honest = next.honest_finds(rules);
    assert_eq!(honest.honest_work(rules), 2);
    assert_eq!(next.attacker_finds(rules, false).attacker_work(rules, 1), 3);
    // Adopting that honest share leaves the second in reach, one deeper.
    let (reward, after) = honest.adopt(rules);
    assert_eq!(
        reward,
        Reward {
            attacker: 9,
            honest: 11
        }
    );
    assert_eq!(
        after.pending,
        Pending::Attacker {
            depths: 0b100,
            honest_reach: None
        }
    );
}

#[test]
fn an_override_leaves_the_first_honest_share_to_the_next_honest_one() {
    let rules = Rules::ShareChain;
    let ahead = race(2, 1, Fork::Relevant);
    assert_eq!(ahead.overriding_prefix(rules), Some(2));
    let (reward, next) = ahead.attacker_wins(rules, 2);
    assert_eq!(
        reward,
        Reward {
            attacker: 20,
            honest: 0
        }
    );
    assert_eq!(
        next.pending,
        Pending::Honest {
            depths: 0b010,
            named: 0
        }
    );
    let honest = next.honest_finds(rules);
    assert_eq!(honest.honest_work(rules), 2);
    let (reward, _) = honest.adopt(rules);
    assert_eq!(
        reward,
        Reward {
            attacker: 0,
            honest: 20
        }
    );
}

#[test]
fn the_attacker_can_name_the_honest_orphan_of_a_race_it_won() {
    let rules = Rules::ShareChain;
    let won = race(2, 1, Fork::Relevant);
    assert!(won.actions(rules, 8).contains(&Action::OverrideAbsorbing));
    let (_, next) = won.attacker_wins(rules, 2);
    // The orphan, one below the fork point, is a sibling of the attacker's
    // first share: in reach of its next share's middle offset.
    assert_eq!(next.absorbable(rules), 0b010);
    let ahead = won
        .outcomes(rules, Action::OverrideAbsorbing)
        .into_iter()
        .find(|(event, _, _)| *event == Event::Attacker)
        .map(|(_, _, after)| after)
        .expect("the attacker may find the next share");
    assert_eq!(ahead, next.attacker_finds(rules, true));
    assert_eq!(ahead.absorbed, 1);
    assert_eq!(
        ahead.pending,
        Pending::Honest {
            depths: 0b010,
            named: 0b010
        }
    );
    assert_eq!(ahead.lead(rules), 2);
    // The next honest share names it too, on its own branch.
    let tied = ahead.honest_finds(rules);
    assert_eq!(tied.lead(rules), 0);
    // Won by the attacker's chain, it is paid there; only the race's own
    // honest share is left in reach.
    let (reward, after) = tied.attacker_wins(rules, 1);
    assert_eq!(
        reward,
        Reward {
            attacker: 11,
            honest: 9
        }
    );
    assert_eq!(
        after.pending,
        Pending::Honest {
            depths: 0b001,
            named: 0
        }
    );
}

#[test]
fn sibling_uncles_leave_the_attacker_only_the_race_s_first_honest_share() {
    let behind = race(2, 2, Fork::Relevant);
    assert_eq!(behind.absorbable(Rules::ShareChain), 0b110);
    assert_eq!(behind.absorbable(Rules::SiblingUncles), 0b010);
    // Of its lost shares only the first is a sibling of the honest chain.
    let lost = race(3, 3, Fork::Relevant);
    let (_, share_chain) = lost.adopt(Rules::ShareChain);
    let (_, siblings) = lost.adopt(Rules::SiblingUncles);
    assert_eq!(
        share_chain.pending,
        Pending::Attacker {
            depths: 0b111,
            honest_reach: Some(2)
        }
    );
    assert_eq!(
        siblings.pending,
        Pending::Attacker {
            depths: 0b100,
            honest_reach: Some(2)
        }
    );
}

#[test]
fn the_best_policy_plays_on_the_tree_as_the_model_says() {
    [Rules::ShareChain, Rules::SiblingUncles]
        .into_iter()
        .for_each(|rules| {
            let model = Model::build(rules, 6);
            let (earnings, policy) = model.optimum(0.3, 0.5);
            let replay = model.replay(0.3, 0.5, &policy, 40_000, &SimulationRandom::from_seed(5));
            assert_eq!(replay.mismatches, 0, "{}", rules.name());
            assert!(
                (earnings.revenue() - replay.outcome.attacker_revenue).abs() < 0.01,
                "{}: MDP {}, tree {}",
                rules.name(),
                earnings.revenue(),
                replay.outcome.attacker_revenue
            );
        });
}

#[test]
fn a_tie_won_by_honest_miners_on_the_attacker_s_side_pays_its_prefix() {
    let rules = Rules::ShareChain;
    let tie = race(3, 1, Fork::Active);
    assert_eq!(tie.tying_prefix(rules), Some(1));
    let events = tie.events(rules, false);
    let (_, reward, next) = events
        .iter()
        .find(|(event, _, _)| *event == Event::TieWon)
        .copied()
        .expect("a running tie can be won");
    assert_eq!(
        reward,
        Reward {
            attacker: 10,
            honest: 0
        }
    );
    // The honest share on the attacker's first share names the honest one
    // it orphaned and races the two still withheld.
    assert_eq!(next.attacker_shares, 2);
    assert_eq!(next.honest_shares, 1);
    assert_eq!(next.honest_work(rules), 2);
    assert_eq!(next.fork, Fork::Relevant);
}

#[test]
fn the_model_s_sm1_matches_the_tree_under_the_share_chain_rules() {
    let rules = Rules::ShareChain;
    let model = Model::build(rules, 12);
    let policy = model.strategy_policy(Strategy::SM1);
    let mdp = model.evaluate(0.3, 0.5, &policy).revenue();
    let tree = run(
        rules,
        Plan::Withhold(Strategy::SM1),
        0.3,
        0.5,
        100_000,
        &SimulationRandom::from_seed(7),
    );
    assert!(
        (mdp - tree.attacker_revenue).abs() < 0.006,
        "MDP {mdp}, tree {}",
        tree.attacker_revenue
    );
}

#[test]
fn the_tables_cover_the_checks_every_rule_set_and_the_thresholds() {
    // Races of two shares a side: every table, each solved in a moment.
    let text = tables(1, 2, 2, 300);
    [
        "### Check: Bitcoin's rules against Sapirshtein et al.",
        "### Check: strategies of the tree simulation in the MDP",
        "### Check: the best attack played on the tree simulation",
        "### Best attack: Bitcoin (no uncles)",
        "### Best attack: uncles paid, not in fork choice",
        "### Best attack: share chain (uncle work in fork choice)",
        "### Best attack: share chain, uncles only siblings (proposed)",
        "### Smallest attacker part where the best attack gains",
    ]
    .into_iter()
    .for_each(|heading| assert!(text.contains(heading), "missing {heading}"));
}
