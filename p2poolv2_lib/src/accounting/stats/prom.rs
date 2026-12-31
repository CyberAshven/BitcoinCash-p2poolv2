// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::accounting::stats::metrics::PoolMetrics;
use std::borrow::Cow;
use std::time::SystemTime;

const TWO32: f64 = (1u64 << 32) as f64;

/// Escape a label value as the Prometheus text exposition format requires:
/// a backslash, double quote or line feed is written as `\\`, `\"` or `\n`.
///
/// A worker name is whatever the miner sent, and so is the payout address
/// when addresses are not validated. Written raw, a quote or line feed
/// could end the label or the line early, and the rest would be read as
/// samples of its own. A value with none of the three is returned without
/// a copy.
pub fn escape_label_value(value: &str) -> Cow<'_, str> {
    if value.contains(['\\', '"', '\n']) {
        let mut escaped = String::with_capacity(value.len() + 8);
        for character in value.chars() {
            match character {
                '\\' => escaped.push_str("\\\\"),
                '"' => escaped.push_str("\\\""),
                '\n' => escaped.push_str("\\n"),
                other => escaped.push(other),
            }
        }
        Cow::Owned(escaped)
    } else {
        Cow::Borrowed(value)
    }
}

impl PoolMetrics {
    pub fn get_exposition(&self) -> String {
        let mut output = String::new();

        // Counters
        output.push_str("# HELP shares_accepted_total Total number of accepted shares\n");
        output.push_str("# TYPE shares_accepted_total counter\n");
        output.push_str(&format!("shares_accepted_total {}\n", self.accepted_total));
        output.push('\n');

        output.push_str("# HELP accepted_difficulty_total Total difficulty of accepted shares\n");
        output.push_str("# TYPE accepted_difficulty_total counter\n");
        output.push_str(&format!(
            "accepted_difficulty_total {}\n",
            self.accepted_difficulty_total
        ));
        output.push('\n');

        output.push_str("# HELP shares_rejected_total Total number of rejected shares\n");
        output.push_str("# TYPE shares_rejected_total counter\n");
        output.push_str(&format!("shares_rejected_total {}\n", self.rejected_total));
        output.push('\n');

        output.push_str(
            "# HELP stale_shares_dropped_total Found shares dropped because no future block can reference them as uncles\n",
        );
        output.push_str("# TYPE stale_shares_dropped_total counter\n");
        output.push_str(&format!(
            "stale_shares_dropped_total {}\n",
            self.stale_shares_dropped_total
        ));
        output.push('\n');

        output.push_str("# HELP best_share Highest difficulty share\n");
        output.push_str("# TYPE best_share gauge\n");
        output.push_str(&format!("best_share {}\n", self.best_share));
        output.push('\n');

        output.push_str("# HELP best_share_ever Highest difficulty share across restarts\n");
        output.push_str("# TYPE best_share_ever gauge\n");
        output.push_str(&format!("best_share_ever {}\n", self.best_share_ever));
        output.push('\n');

        output.push_str("# HELP pool_difficulty Current pool difficulty\n");
        output.push_str("# TYPE pool_difficulty gauge\n");
        output.push_str(&format!("pool_difficulty {}\n", self.pool_difficulty));
        output.push('\n');

        output.push_str("# HELP start_time_seconds Pool start time in Unix timestamp\n");
        output.push_str("# TYPE start_time_seconds gauge\n");
        output.push_str(&format!("start_time_seconds {}\n", self.start_time));
        output.push('\n');

        output.push_str("# HELP last_update_seconds Last update time in Unix timestamp\n");
        output.push_str("# TYPE last_update_seconds gauge\n");
        output.push_str(&format!(
            "last_update_seconds {}\n",
            self.lastupdate.unwrap_or(0)
        ));
        output.push('\n');

        output.push_str(
            "# HELP work_since_last_block Confirmed sharechain pool difficulty since the pool last found a block\n",
        );
        output.push_str("# TYPE work_since_last_block gauge\n");
        output.push_str(&format!(
            "work_since_last_block {}\n",
            self.work_since_last_block
        ));
        output.push('\n');

        output.push_str(
            "# HELP weak_shares_carried_by_node_total Weak shares carried by the shares this node's miners found\n",
        );
        output.push_str("# TYPE weak_shares_carried_by_node_total counter\n");
        output.push_str(&format!(
            "weak_shares_carried_by_node_total {}\n",
            self.weak_shares_carried_by_node
        ));
        output.push('\n');

        output.push_str(
            "# HELP weak_shares_carried_on_chain_total Weak shares carried by the shares confirmed on the share chain while it was current\n",
        );
        output.push_str("# TYPE weak_shares_carried_on_chain_total counter\n");
        output.push_str(&format!(
            "weak_shares_carried_on_chain_total {}\n",
            self.weak_shares_carried_on_chain
        ));
        output.push('\n');

        output.push_str(&self.found_block_submission_expositions());

        output.push_str(&self.get_worker_expositions());

        output
    }

    /// Found blocks sent to BCHN nodes since start, by node and outcome, and
    /// the times one was sent again. The node label is `primary` for
    /// `[bitcoinrpc]` and `extra1` and on for `[[submit_nodes]]`, never a URL.
    fn found_block_submission_expositions(&self) -> String {
        let mut output = String::with_capacity(
            320 + 96 * (self.found_block_submissions.len() + self.found_block_submit_retries.len()),
        );
        output.push_str(
            "# HELP found_block_submissions_total Found blocks sent to a Bitcoin Cash node, by node and outcome\n",
        );
        output.push_str("# TYPE found_block_submissions_total counter\n");
        for ((node, outcome), count) in &self.found_block_submissions {
            output.push_str(&format!(
                "found_block_submissions_total{{node=\"{node}\",outcome=\"{outcome}\"}} {count}\n"
            ));
        }
        output.push('\n');
        output.push_str(
            "# HELP found_block_submit_retries_total Times a found block was sent again to a Bitcoin Cash node after a connection error, time-out or busy node\n",
        );
        output.push_str("# TYPE found_block_submit_retries_total counter\n");
        for (node, retries) in &self.found_block_submit_retries {
            output.push_str(&format!(
                "found_block_submit_retries_total{{node=\"{node}\"}} {retries}\n"
            ));
        }
        output.push('\n');
        output
    }

    fn get_worker_expositions(&self) -> String {
        let mut output = String::new();

        let current_time = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        // Collect non-expired users with non-expired active workers
        let active_users: Vec<_> = self
            .users
            .iter()
            .filter(|(_, u)| {
                !u.should_remove(current_time)
                    && u.active_workers()
                        .any(|(_, w)| !w.should_remove(current_time))
            })
            .collect();

        // Collect non-expired users with any shares
        let some_shares_users: Vec<_> = self
            .users
            .iter()
            .filter(|(_, u)| !u.should_remove(current_time) && u.shares_valid_total > 0)
            .collect();

        // User metrics with payout_address label
        output.push_str("# HELP user_shares_valid_total Total valid shares submitted by user, by payout address\n");
        output.push_str("# TYPE user_shares_valid_total counter\n");
        for (btcaddress, user) in &some_shares_users {
            output.push_str(&format!(
                "user_shares_valid_total{{payout_address=\"{}\"}} {:.0}\n",
                escape_label_value(btcaddress),
                (user.shares_valid_total as f64) * TWO32
            ));
        }
        output.push('\n');

        // Worker metrics with payout_address and workername labels
        output
            .push_str("# HELP worker_shares_valid_total Total valid shares submitted by worker\n");
        output.push_str("# TYPE worker_shares_valid_total counter\n");
        for (btcaddress, user) in &active_users {
            for (workername, worker) in user
                .active_workers()
                .filter(|(_, w)| !w.should_remove(current_time))
            {
                let display_name = if workername.is_empty() {
                    "unnamed"
                } else {
                    workername
                };
                output.push_str(&format!(
                    "worker_shares_valid_total{{payout_address=\"{}\",workername=\"{}\"}} {:.0}\n",
                    escape_label_value(btcaddress),
                    escape_label_value(display_name),
                    (worker.shares_valid_total as f64) * TWO32
                ));
            }
        }
        output.push('\n');

        output.push_str("# HELP worker_best_share Best share difficulty for this session\n");
        output.push_str("# TYPE worker_best_share gauge\n");
        for (btcaddress, user) in &active_users {
            for (workername, worker) in user
                .active_workers()
                .filter(|(_, w)| !w.should_remove(current_time))
            {
                let display_name = if workername.is_empty() {
                    "unnamed"
                } else {
                    workername
                };
                output.push_str(&format!(
                    "worker_best_share{{payout_address=\"{}\",workername=\"{}\"}} {}\n",
                    escape_label_value(btcaddress),
                    escape_label_value(display_name),
                    worker.best_share
                ));
            }
        }
        output.push('\n');

        output.push_str(
            "# HELP worker_best_share_ever Best share difficulty ever submitted by worker\n",
        );
        output.push_str("# TYPE worker_best_share_ever gauge\n");
        for (btcaddress, user) in &active_users {
            for (workername, worker) in user
                .active_workers()
                .filter(|(_, w)| !w.should_remove(current_time))
            {
                let display_name = if workername.is_empty() {
                    "unnamed"
                } else {
                    workername
                };
                output.push_str(&format!(
                    "worker_best_share_ever{{payout_address=\"{}\",workername=\"{}\"}} {}\n",
                    escape_label_value(btcaddress),
                    escape_label_value(display_name),
                    worker.best_share_ever
                ));
            }
        }
        output.push('\n');

        output
            .push_str("# HELP worker_last_share_at Last share submission time in Unix timestamp\n");
        output.push_str("# TYPE worker_last_share_at gauge\n");
        for (btcaddress, user) in &active_users {
            for (workername, worker) in user
                .active_workers()
                .filter(|(_, w)| !w.should_remove(current_time))
            {
                let display_name = if workername.is_empty() {
                    "unnamed"
                } else {
                    workername
                };
                output.push_str(&format!(
                    "worker_last_share_at{{payout_address=\"{}\",workername=\"{}\"}} {}\n",
                    escape_label_value(btcaddress),
                    escape_label_value(display_name),
                    worker.last_share_at
                ));
            }
        }
        output.push('\n');

        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounting::stats::user::User;
    use crate::accounting::stats::worker::Worker;
    use std::borrow::Cow;
    use std::collections::{BTreeMap, HashMap};
    use std::time::SystemTime;

    #[test]
    fn found_block_submissions_are_exposed_by_node_and_outcome() {
        let metrics = PoolMetrics {
            found_block_submissions: BTreeMap::from([
                (("primary".to_string(), "accepted".to_string()), 2),
                (("extra1".to_string(), "failed".to_string()), 1),
            ]),
            found_block_submit_retries: BTreeMap::from([
                ("primary".to_string(), 0),
                ("extra1".to_string(), 7),
            ]),
            ..Default::default()
        };

        let exposition = metrics.get_exposition();

        assert!(exposition.contains("# TYPE found_block_submissions_total counter"));
        assert!(
            exposition.contains(
                "found_block_submissions_total{node=\"primary\",outcome=\"accepted\"} 2\n"
            )
        );
        assert!(
            exposition
                .contains("found_block_submissions_total{node=\"extra1\",outcome=\"failed\"} 1\n")
        );
        assert!(exposition.contains("found_block_submit_retries_total{node=\"extra1\"} 7\n"));
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    #[test]
    fn test_get_exposition_format() {
        let metrics = PoolMetrics {
            accepted_total: 100,
            accepted_difficulty_total: 1,
            rejected_total: 5,
            best_share: 500,
            best_share_ever: 500,
            pool_difficulty: 1000.0,
            start_time: 1234567890,
            lastupdate: Some(1234567900),
            stale_shares_dropped_total: 3,
            ..Default::default()
        };

        let exposition = metrics.get_exposition();

        // Check that it contains the expected metrics
        assert!(exposition.contains(&format!("shares_accepted_total {}", 100)));
        assert!(exposition.contains(&format!("accepted_difficulty_total {}", 1)));
        assert!(exposition.contains("shares_rejected_total 5"));
        assert!(exposition.contains("stale_shares_dropped_total 3"));
        assert!(exposition.contains("# TYPE stale_shares_dropped_total counter"));
        assert!(exposition.contains("best_share 500"));
        assert!(exposition.contains("best_share_ever 500"));
        assert!(exposition.contains("difficulty 1000"));
        assert!(exposition.contains("start_time_seconds 1234567890"));
        assert!(exposition.contains("last_update_seconds 1234567900"));

        // Check that it contains HELP and TYPE comments
        assert!(exposition.contains("# HELP shares_accepted_total"));
        assert!(exposition.contains("# TYPE shares_accepted_total counter"));
    }

    #[test]
    fn test_effort_exposition() {
        let metrics = PoolMetrics {
            work_since_last_block: 12345.0,
            ..Default::default()
        };

        let exposition = metrics.get_exposition();

        assert!(exposition.contains("# TYPE work_since_last_block gauge"));
        assert!(exposition.contains("work_since_last_block 12345"));
    }

    #[test]
    fn test_get_worker_expositions() {
        use crate::accounting::stats::worker::Worker;

        let recent = now();
        let mut users = HashMap::new();

        let mut user1 = User {
            last_share_at: recent,
            shares_valid_total: 42,
            best_share: 1000,
            best_share_ever: 2000,
            ..Default::default()
        };

        let worker1 = Worker {
            last_share_at: recent,
            shares_valid_total: 20,
            active: true,
            best_share: 800,
            best_share_ever: 1500,
            on_old_jobs: Vec::new(),
        };

        let worker2 = Worker {
            last_share_at: recent,
            shares_valid_total: 22,
            active: false,
            best_share: 600,
            best_share_ever: 0,
            on_old_jobs: Vec::new(),
        };

        user1.workers.insert("worker1".to_string(), worker1);
        user1.workers.insert("worker2".to_string(), worker2);

        users.insert("bc1quser1".to_string(), user1);

        let metrics = PoolMetrics {
            users,
            ..Default::default()
        };

        let exposition = metrics.get_exposition();

        // Check user-level shares_valid_total metric
        assert!(exposition.contains("# HELP user_shares_valid_total"));
        assert!(exposition.contains("# TYPE user_shares_valid_total counter"));
        assert!(exposition.contains(&format!(
            r#"user_shares_valid_total{{payout_address="bc1quser1"}} {:.0}"#,
            42.0 * TWO32
        )));

        // Check worker metrics are present for active worker1
        assert!(exposition.contains("# HELP worker_shares_valid"));
        assert!(exposition.contains("# TYPE worker_shares_valid_total counter"));
        assert!(exposition.contains(&format!(
            r#"worker_shares_valid_total{{payout_address="bc1quser1",workername="worker1"}} {:.0}"#,
            20.0 * TWO32
        )));
        // Inactive worker2 should NOT be present
        assert!(!exposition.contains(&format!(
            r#"worker_shares_valid_total{{payout_address="bc1quser1",workername="worker2"}} {:.0}"#,
            22.0 * TWO32
        )));

        assert!(exposition.contains("# HELP worker_best_share"));
        assert!(exposition.contains("# TYPE worker_best_share gauge"));
        assert!(exposition.contains(
            "worker_best_share{payout_address=\"bc1quser1\",workername=\"worker1\"} 800"
        ));
        // Inactive worker2 should NOT be present
        assert!(!exposition.contains(
            "worker_best_share{payout_address=\"bc1quser1\",workername=\"worker2\"} 600"
        ));

        assert!(exposition.contains("# HELP worker_best_share_ever"));
        assert!(exposition.contains("# TYPE worker_best_share_ever gauge"));
        assert!(exposition.contains(
            "worker_best_share_ever{payout_address=\"bc1quser1\",workername=\"worker1\"} 1500"
        ));
        // Inactive worker2 should NOT be present
        assert!(!exposition.contains(
            "worker_best_share_ever{payout_address=\"bc1quser1\",workername=\"worker2\"} 0"
        ));

        assert!(exposition.contains("# HELP worker_last_share_at"));
        assert!(exposition.contains("# TYPE worker_last_share_at gauge"));
        assert!(exposition.contains(&format!(
            "worker_last_share_at{{payout_address=\"bc1quser1\",workername=\"worker1\"}} {recent}"
        )));
        // Inactive worker2 should NOT be present
        assert!(!exposition.contains(&format!(
            "worker_last_share_at{{payout_address=\"bc1quser1\",workername=\"worker2\"}} {recent}"
        )));

        // Verify no p2pool_ prefix
        assert!(!exposition.contains("p2pool_"));
    }

    #[test]
    fn test_empty_workername_becomes_unnamed() {
        use crate::accounting::stats::worker::Worker;

        let recent = now();
        let mut users = HashMap::new();

        let mut user1 = User {
            last_share_at: recent,
            shares_valid_total: 10,
            best_share: 500,
            best_share_ever: 500,
            ..Default::default()
        };

        let worker_with_empty_name = Worker {
            last_share_at: recent,
            shares_valid_total: 10,
            active: true,
            best_share: 500,
            best_share_ever: 500,
            on_old_jobs: Vec::new(),
        };

        user1.workers.insert("".to_string(), worker_with_empty_name);
        users.insert("bc1qtest".to_string(), user1);

        let metrics = PoolMetrics {
            users,
            ..Default::default()
        };

        let exposition = metrics.get_exposition();

        // Check user-level metric
        assert!(exposition.contains(&format!(
            r#"user_shares_valid_total{{payout_address="bc1qtest"}} {:.0}"#,
            10.0 * TWO32
        )));

        // Verify that empty workername is replaced with "unnamed"
        assert!(exposition.contains(r#"workername="unnamed""#));
        assert!(exposition.contains(&format!(
            r#"worker_shares_valid_total{{payout_address="bc1qtest",workername="unnamed"}} {:.0}"#,
            10.0 * TWO32
        )));
        assert!(
            exposition.contains(
                r#"worker_best_share{payout_address="bc1qtest",workername="unnamed"} 500"#
            )
        );
        assert!(exposition.contains(
            r#"worker_best_share_ever{payout_address="bc1qtest",workername="unnamed"} 500"#
        ));
        assert!(exposition.contains(&format!(
            r#"worker_last_share_at{{payout_address="bc1qtest",workername="unnamed"}} {recent}"#
        )));
    }

    #[test]
    fn a_workername_with_quote_backslash_and_newline_is_escaped() {
        let recent = now();
        let worker = Worker {
            last_share_at: recent,
            shares_valid_total: 10,
            active: true,
            best_share: 500,
            best_share_ever: 500,
            on_old_jobs: Vec::new(),
        };
        let user = User {
            last_share_at: recent,
            shares_valid_total: 10,
            workers: HashMap::from([("rig\"1\\\nfake_metric 1".to_string(), worker)]),
            best_share: 500,
            best_share_ever: 500,
        };
        let metrics = PoolMetrics {
            users: HashMap::from([("bc1qtest".to_string(), user)]),
            ..Default::default()
        };

        let exposition = metrics.get_exposition();

        assert!(exposition.contains(&format!(
            r#"worker_shares_valid_total{{payout_address="bc1qtest",workername="rig\"1\\\nfake_metric 1"}} {:.0}"#,
            10.0 * TWO32
        )));
        assert!(exposition.contains(
            r#"worker_best_share{payout_address="bc1qtest",workername="rig\"1\\\nfake_metric 1"} 500"#
        ));
        assert!(exposition.contains(
            r#"worker_best_share_ever{payout_address="bc1qtest",workername="rig\"1\\\nfake_metric 1"} 500"#
        ));
        assert!(exposition.contains(&format!(
            r#"worker_last_share_at{{payout_address="bc1qtest",workername="rig\"1\\\nfake_metric 1"}} {recent}"#
        )));
    }

    #[test]
    fn a_hostile_payout_address_and_workername_add_no_samples() {
        let recent = now();
        let worker = Worker {
            last_share_at: recent,
            shares_valid_total: 10,
            active: true,
            best_share: 500,
            best_share_ever: 500,
            on_old_jobs: Vec::new(),
        };
        let user = User {
            last_share_at: recent,
            shares_valid_total: 10,
            workers: HashMap::from([("rig\nfake_worker_metric 1".to_string(), worker)]),
            best_share: 500,
            best_share_ever: 500,
        };
        let metrics = PoolMetrics {
            users: HashMap::from([("bc1q\"x\nfake_user_metric 1".to_string(), user)]),
            ..Default::default()
        };

        let worker_expositions = metrics.get_worker_expositions();

        // Five families, each a HELP, a TYPE, one sample and a blank line.
        assert_eq!(worker_expositions.lines().count(), 20);
        assert_eq!(
            worker_expositions
                .lines()
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .count(),
            5
        );
        assert!(
            !worker_expositions
                .lines()
                .any(|line| line.starts_with("fake_"))
        );
        assert!(worker_expositions.contains(&format!(
            r#"user_shares_valid_total{{payout_address="bc1q\"x\nfake_user_metric 1"}} {:.0}"#,
            10.0 * TWO32
        )));
    }

    #[test]
    fn an_ordinary_label_value_is_unchanged() {
        assert!(matches!(
            escape_label_value("bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a"),
            Cow::Borrowed("bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a")
        ));
        assert!(matches!(
            escape_label_value("rig-01.backup_2"),
            Cow::Borrowed("rig-01.backup_2")
        ));
    }
}
