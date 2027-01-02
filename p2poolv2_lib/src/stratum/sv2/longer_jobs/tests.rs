// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use bitcoin::hashes::Hash;
use tokio::time::advance;

#[tokio::test(start_paused = true)]
async fn job_shorter_than_min_duration_is_ignored_and_exact_min_is_recorded() {
    let mut tracker = ChannelLongerJobs::new();
    let mark = TemplateMark {
        bch_prev: BlockHash::from_byte_array([1; 32]),
        bch_bits: 0x1d00_ffff,
        share_parent: BlockHash::from_byte_array([10; 32]),
    };

    tracker.on_job_sent(Instant::now(), mark);
    advance(MIN_JOB_DURATION - Duration::from_millis(1)).await;
    tracker.on_job_sent(Instant::now(), mark);
    assert_eq!(tracker.sample_count(), 0);

    advance(MIN_JOB_DURATION).await;
    tracker.on_job_sent(Instant::now(), mark);
    assert_eq!(tracker.sample_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn job_at_max_sample_duration_is_recorded_and_one_ms_longer_is_ignored() {
    let mut tracker = ChannelLongerJobs::new();
    let mark = TemplateMark {
        bch_prev: BlockHash::from_byte_array([2; 32]),
        bch_bits: 0x1d00_ffff,
        share_parent: BlockHash::from_byte_array([20; 32]),
    };

    tracker.on_job_sent(Instant::now(), mark);
    advance(MAX_SAMPLE_DURATION).await;
    tracker.on_job_sent(Instant::now(), mark);
    assert_eq!(tracker.sample_count(), 1);

    advance(MAX_SAMPLE_DURATION + Duration::from_millis(1)).await;
    tracker.on_job_sent(Instant::now(), mark);
    assert_eq!(tracker.sample_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn share_one_ms_before_early_window_is_early_and_at_window_is_steady() {
    let mut tracker = ChannelLongerJobs::new();
    let mark = TemplateMark {
        bch_prev: BlockHash::from_byte_array([3; 32]),
        bch_bits: 0x1d00_ffff,
        share_parent: BlockHash::from_byte_array([30; 32]),
    };

    tracker.on_job_sent(Instant::now(), mark);
    advance(EARLY_WINDOW - Duration::from_millis(1)).await;
    tracker.record_accepted_share(Instant::now(), 1);
    advance(Duration::from_millis(1)).await;
    tracker.record_accepted_share(Instant::now(), 1);
    advance(Duration::from_secs(8)).await;
    tracker.on_job_sent(Instant::now(), mark);

    let estimate = tracker
        .estimate()
        .expect("one completed job with steady share");
    assert_eq!(estimate.expected_early, 0.4);
    assert!((estimate.lost_secs - (-6.0)).abs() < 1e-9);
}

#[tokio::test(start_paused = true)]
async fn zero_pause_miner_with_varying_rates_never_enters_longer_jobs() {
    let mut tracker = ChannelLongerJobs::new();
    let budget = Arc::new(Mutex::new(LongerJobsBudget::default()));
    let bch_prev = BlockHash::from_byte_array([4; 32]);
    let mark = TemplateMark {
        bch_prev,
        bch_bits: 0x1d00_ffff,
        share_parent: BlockHash::from_byte_array([40; 32]),
    };

    for round in 0u8..12 {
        let round_mark = TemplateMark {
            share_parent: BlockHash::from_byte_array([40 + round; 32]),
            ..mark
        };
        tracker.on_job_sent(Instant::now(), round_mark);
        let (early_count, steady_multiplier, steady_secs) = match round % 3 {
            0 => (2, 4, 8),
            1 => (4, 9, 18),
            _ => (6, 14, 28),
        };
        let steady_count = early_count * steady_multiplier;
        let steady_duration = Duration::from_secs(steady_secs);
        for _ in 0..early_count {
            tracker.record_accepted_share(Instant::now(), 10);
        }
        advance(EARLY_WINDOW).await;
        for _ in 0..steady_count {
            tracker.record_accepted_share(Instant::now(), 10);
        }
        advance(steady_duration).await;
    }
    let next_mark = TemplateMark {
        share_parent: BlockHash::from_byte_array([99; 32]),
        ..mark
    };
    tracker.on_job_sent(Instant::now(), next_mark);

    let estimate = tracker.estimate().expect("estimate present");
    assert!(estimate.expected_early >= MIN_EXPECTED_EARLY);
    assert!(estimate.lost_secs.abs() < 1e-9);
    let (decision, transition) = tracker.evaluate_template(
        Instant::now(),
        next_mark,
        Ok(()),
        Some(1.0e15),
        Some(0.02),
        &budget,
    );
    assert_eq!(decision, HoldDecision::Send);
    assert_eq!(transition, None);
    assert!(!tracker.is_active());
    assert_eq!(budget.lock().unwrap().active_claims(), 0);
}

#[tokio::test(start_paused = true)]
async fn pipeline_delay_miner_with_no_net_loss_stays_off_longer_jobs() {
    let mut tracker = ChannelLongerJobs::new();
    let budget = Arc::new(Mutex::new(LongerJobsBudget::default()));
    let mark = TemplateMark {
        bch_prev: BlockHash::from_byte_array([5; 32]),
        bch_bits: 0x1d00_ffff,
        share_parent: BlockHash::from_byte_array([50; 32]),
    };

    for round in 0u8..12 {
        let round_mark = TemplateMark {
            share_parent: BlockHash::from_byte_array([50 + round; 32]),
            ..mark
        };
        tracker.on_job_sent(Instant::now(), round_mark);
        advance(Duration::from_millis(1_500)).await;
        for _ in 0..4 {
            tracker.record_accepted_share(Instant::now(), 1);
        }
        advance(Duration::from_millis(500)).await;
        for _ in 0..16 {
            tracker.record_accepted_share(Instant::now(), 1);
        }
        advance(Duration::from_secs(8)).await;
    }
    let next_mark = TemplateMark {
        share_parent: BlockHash::from_byte_array([90; 32]),
        ..mark
    };
    tracker.on_job_sent(Instant::now(), next_mark);

    let estimate = tracker.estimate().expect("estimate present");
    assert!(estimate.expected_early >= MIN_EXPECTED_EARLY);
    assert!(estimate.lost_secs.abs() < 1e-9);
    let (decision, transition) = tracker.evaluate_template(
        Instant::now(),
        next_mark,
        Ok(()),
        Some(1.0e15),
        Some(0.02),
        &budget,
    );
    assert_eq!(decision, HoldDecision::Send);
    assert_eq!(transition, None);
    assert!(!tracker.is_active());
}

#[tokio::test(start_paused = true)]
async fn sparse_miner_below_min_expected_early_stays_off_longer_jobs() {
    let mut tracker = ChannelLongerJobs::new();
    let budget = Arc::new(Mutex::new(LongerJobsBudget::default()));
    let mark = TemplateMark {
        bch_prev: BlockHash::from_byte_array([6; 32]),
        bch_bits: 0x1d00_ffff,
        share_parent: BlockHash::from_byte_array([60; 32]),
    };

    for round in 0u8..14 {
        let round_mark = TemplateMark {
            share_parent: BlockHash::from_byte_array([60 + round; 32]),
            ..mark
        };
        tracker.on_job_sent(Instant::now(), round_mark);
        advance(EARLY_WINDOW).await;
        for _ in 0..5 {
            tracker.record_accepted_share(Instant::now(), 1);
        }
        advance(Duration::from_secs(8)).await;
    }
    let next_mark = TemplateMark {
        share_parent: BlockHash::from_byte_array([91; 32]),
        ..mark
    };
    tracker.on_job_sent(Instant::now(), next_mark);

    let estimate = tracker.estimate().expect("estimate present");
    assert!(estimate.expected_early < MIN_EXPECTED_EARLY);
    let (decision, transition) = tracker.evaluate_template(
        Instant::now(),
        next_mark,
        Ok(()),
        Some(1.0e15),
        Some(0.02),
        &budget,
    );
    assert_eq!(decision, HoldDecision::Send);
    assert_eq!(transition, None);
    assert!(!tracker.is_active());
}

#[tokio::test(start_paused = true)]
async fn pausing_miner_enters_holds_two_shares_handles_overrides_and_exits() {
    let mut tracker = ChannelLongerJobs::new();
    let budget = Arc::new(Mutex::new(LongerJobsBudget::default()));
    let bch_prev = BlockHash::from_byte_array([7; 32]);
    let bch_bits = 0x1d00_ffff;

    for round in 0u8..5 {
        let round_mark = TemplateMark {
            bch_prev,
            bch_bits,
            share_parent: BlockHash::from_byte_array([1 + round; 32]),
        };
        tracker.on_job_sent(Instant::now(), round_mark);
        advance(Duration::from_millis(700)).await;
        for _ in 0..13 {
            tracker.record_accepted_share(Instant::now(), 1);
        }
        advance(Duration::from_millis(1_300)).await;
        for _ in 0..80 {
            tracker.record_accepted_share(Instant::now(), 1);
        }
        advance(Duration::from_secs(8)).await;
    }
    let sent_mark = TemplateMark {
        bch_prev,
        bch_bits,
        share_parent: BlockHash::from_byte_array([10; 32]),
    };
    tracker.on_job_sent(Instant::now(), sent_mark);

    let estimate = tracker.estimate().expect("estimate present");
    assert!(estimate.expected_early >= MIN_EXPECTED_EARLY);
    assert!(estimate.lost_secs > 0.6 && estimate.lost_secs < 0.8);
    assert!(estimate.z_score >= ENTER_Z_SCORE);
    let pool_hashrate = estimate.channel_hashrate.expect("channel hashrate") * 10.0;

    let first_skip = TemplateMark {
        bch_prev,
        bch_bits,
        share_parent: BlockHash::from_byte_array([11; 32]),
    };
    let (decision, transition) = tracker.evaluate_template(
        Instant::now(),
        first_skip,
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &budget,
    );
    assert_eq!(decision, HoldDecision::Hold);
    assert!(matches!(
        transition,
        Some(LongerJobsTransition::Entered { .. })
    ));
    assert!(tracker.is_active());
    assert_eq!(budget.lock().unwrap().active_claims(), 1);

    let (duplicate_decision, duplicate_transition) = tracker.evaluate_template(
        Instant::now(),
        first_skip,
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &budget,
    );
    assert_eq!(duplicate_decision, HoldDecision::Hold);
    assert_eq!(duplicate_transition, None);

    let second_skip = TemplateMark {
        bch_prev,
        bch_bits,
        share_parent: BlockHash::from_byte_array([12; 32]),
    };
    let (second_decision, _) = tracker.evaluate_template(
        Instant::now(),
        second_skip,
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &budget,
    );
    assert_eq!(second_decision, HoldDecision::Hold);

    let third_share = TemplateMark {
        bch_prev,
        bch_bits,
        share_parent: BlockHash::from_byte_array([13; 32]),
    };
    let (third_decision, _) = tracker.evaluate_template(
        Instant::now(),
        third_share,
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &budget,
    );
    assert_eq!(third_decision, HoldDecision::Send);
    tracker.on_job_sent(Instant::now(), third_share);

    let same_parent_refresh = TemplateMark {
        bch_prev,
        bch_bits,
        share_parent: third_share.share_parent,
    };
    let (refresh_decision, _) = tracker.evaluate_template(
        Instant::now(),
        same_parent_refresh,
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &budget,
    );
    assert_eq!(refresh_decision, HoldDecision::Send);

    let new_block_prev = TemplateMark {
        bch_prev: BlockHash::from_byte_array([8; 32]),
        bch_bits,
        share_parent: BlockHash::from_byte_array([14; 32]),
    };
    let (prev_decision, _) = tracker.evaluate_template(
        Instant::now(),
        new_block_prev,
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &budget,
    );
    assert_eq!(prev_decision, HoldDecision::Send);
    tracker.on_job_sent(Instant::now(), new_block_prev);

    let new_block_bits = TemplateMark {
        bch_prev: new_block_prev.bch_prev,
        bch_bits: 0x1c7f_ffff,
        share_parent: BlockHash::from_byte_array([15; 32]),
    };
    let (bits_decision, _) = tracker.evaluate_template(
        Instant::now(),
        new_block_bits,
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &budget,
    );
    assert_eq!(bits_decision, HoldDecision::Send);
    tracker.on_job_sent(Instant::now(), new_block_bits);

    advance(MAX_JOB_AGE).await;
    let aged_mark = TemplateMark {
        bch_prev: new_block_bits.bch_prev,
        bch_bits: new_block_bits.bch_bits,
        share_parent: BlockHash::from_byte_array([16; 32]),
    };
    let (age_decision, _) = tracker.evaluate_template(
        Instant::now(),
        aged_mark,
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &budget,
    );
    assert_eq!(age_decision, HoldDecision::Send);
    tracker.on_job_sent(Instant::now(), aged_mark);

    for round in 0u8..25 {
        let calm_mark = TemplateMark {
            bch_prev: new_block_bits.bch_prev,
            bch_bits: new_block_bits.bch_bits,
            share_parent: BlockHash::from_byte_array([100 + round; 32]),
        };
        tracker.on_job_sent(Instant::now(), calm_mark);
        for _ in 0..20 {
            tracker.record_accepted_share(Instant::now(), 1);
        }
        advance(EARLY_WINDOW).await;
        for _ in 0..80 {
            tracker.record_accepted_share(Instant::now(), 1);
        }
        advance(Duration::from_secs(8)).await;
    }
    let exit_mark = TemplateMark {
        bch_prev: new_block_bits.bch_prev,
        bch_bits: new_block_bits.bch_bits,
        share_parent: BlockHash::from_byte_array([200; 32]),
    };
    tracker.on_job_sent(Instant::now(), exit_mark);
    let after_exit_mark = TemplateMark {
        share_parent: BlockHash::from_byte_array([201; 32]),
        ..exit_mark
    };
    let (exit_decision, exit_transition) = tracker.evaluate_template(
        Instant::now(),
        after_exit_mark,
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &budget,
    );
    assert_eq!(exit_decision, HoldDecision::Send);
    assert_eq!(
        exit_transition,
        Some(LongerJobsTransition::Left("measured pause dropped"))
    );
    assert!(!tracker.is_active());
    assert_eq!(budget.lock().unwrap().active_claims(), 0);
}

#[test]
fn budget_allows_twenty_percent_and_refuses_just_above_and_solo_miner() {
    let mut budget = LongerJobsBudget::default();

    let first_claim = budget.try_claim(None, 20.0, 100.0, Some(0.02));
    assert!(first_claim.is_some());
    assert_eq!(budget.active_claims(), 1);

    let above_cap = budget.try_claim(None, 0.01, 100.0, Some(0.02));
    assert!(above_cap.is_none());

    budget.release(first_claim.unwrap());
    assert!(budget.try_claim(None, 20.01, 100.0, Some(0.02)).is_none());
    assert!(budget.try_claim(None, 100.0, 100.0, Some(0.02)).is_none());
}

#[tokio::test(start_paused = true)]
async fn budget_claim_drop_frees_slot_and_missing_pool_hashrate_evicts_claim() {
    let budget = Arc::new(Mutex::new(LongerJobsBudget::default()));
    let claim_id = budget
        .lock()
        .unwrap()
        .try_claim(None, 20.0, 100.0, Some(0.02))
        .expect("exact 20 percent allowed");
    let guard = LongerJobsClaim {
        claim_id,
        budget: Arc::clone(&budget),
    };
    assert!(
        budget
            .lock()
            .unwrap()
            .try_claim(None, 1.0, 100.0, Some(0.02))
            .is_none()
    );
    drop(guard);
    assert_eq!(budget.lock().unwrap().active_claims(), 0);
    assert!(
        budget
            .lock()
            .unwrap()
            .try_claim(None, 20.0, 100.0, Some(0.02))
            .is_some()
    );

    let evict_budget = Arc::new(Mutex::new(LongerJobsBudget::default()));
    let mut tracker = ChannelLongerJobs::new();
    let mark = TemplateMark {
        bch_prev: BlockHash::from_byte_array([9; 32]),
        bch_bits: 0x1d00_ffff,
        share_parent: BlockHash::from_byte_array([1; 32]),
    };
    for round in 0u8..5 {
        tracker.on_job_sent(
            Instant::now(),
            TemplateMark {
                share_parent: BlockHash::from_byte_array([1 + round; 32]),
                ..mark
            },
        );
        advance(Duration::from_millis(700)).await;
        for _ in 0..13 {
            tracker.record_accepted_share(Instant::now(), 1);
        }
        advance(Duration::from_millis(1_300)).await;
        for _ in 0..80 {
            tracker.record_accepted_share(Instant::now(), 1);
        }
        advance(Duration::from_secs(8)).await;
    }
    tracker.on_job_sent(Instant::now(), mark);
    let pool_hashrate = tracker.estimate().unwrap().channel_hashrate.unwrap() * 10.0;
    let (_, entered) = tracker.evaluate_template(
        Instant::now(),
        TemplateMark {
            share_parent: BlockHash::from_byte_array([20; 32]),
            ..mark
        },
        Ok(()),
        Some(pool_hashrate),
        Some(0.02),
        &evict_budget,
    );
    assert!(matches!(
        entered,
        Some(LongerJobsTransition::Entered { .. })
    ));
    assert_eq!(evict_budget.lock().unwrap().active_claims(), 1);

    let (decision, evicted) = tracker.evaluate_template(
        Instant::now(),
        TemplateMark {
            share_parent: BlockHash::from_byte_array([21; 32]),
            ..mark
        },
        Ok(()),
        None,
        Some(0.02),
        &evict_budget,
    );
    assert_eq!(decision, HoldDecision::Send);
    assert_eq!(
        evicted,
        Some(LongerJobsTransition::Left("pool hashrate unavailable"))
    );
    assert!(!tracker.is_active());
    assert_eq!(evict_budget.lock().unwrap().active_claims(), 0);
}

#[test]
fn uncle_rate_hysteresis_blocks_new_above_enter_and_evicts_above_exit() {
    let mut budget = LongerJobsBudget::default();

    let claim = budget
        .try_claim(None, 10.0, 100.0, Some(ENTER_MAX_UNCLE_RATE))
        .expect("exact enter threshold allowed");
    assert!(
        budget
            .try_claim(None, 5.0, 100.0, Some(ENTER_MAX_UNCLE_RATE + 0.001))
            .is_none()
    );
    assert_eq!(
        budget.try_claim(Some(claim), 10.0, 100.0, Some(ENTER_MAX_UNCLE_RATE + 0.001)),
        Some(claim)
    );
    assert_eq!(
        budget.try_claim(Some(claim), 10.0, 100.0, Some(EXIT_MAX_UNCLE_RATE)),
        Some(claim)
    );
    assert_eq!(
        budget.try_claim(Some(claim), 10.0, 100.0, Some(EXIT_MAX_UNCLE_RATE + 0.001)),
        None
    );
    assert_eq!(budget.active_claims(), 0);
}

#[tokio::test(start_paused = true)]
async fn window_caps_completed_jobs_at_max_window_jobs() {
    let mut tracker = ChannelLongerJobs::new();
    let mark = TemplateMark {
        bch_prev: BlockHash::from_byte_array([10; 32]),
        bch_bits: 0x1d00_ffff,
        share_parent: BlockHash::from_byte_array([1; 32]),
    };

    for index in 0..200u32 {
        tracker.on_job_sent(Instant::now(), mark);
        advance(MIN_JOB_DURATION).await;
        if index == 199 {
            tracker.on_job_sent(Instant::now(), mark);
        }
    }

    assert_eq!(tracker.sample_count(), MAX_WINDOW_JOBS);
}
