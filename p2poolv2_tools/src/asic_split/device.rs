// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The ASIC's side: one Stratum V1 device, and the jobs it was given.
//!
//! A device subscribes, authorizes under any name, and then gets the jobs of
//! the miners as `mining.notify`. Only a new block sets `clean_jobs`: an ASIC
//! that has to drop its work needs a second or more to find anything again,
//! so with every turn doing that it finds little or nothing. What it finds
//! late for the miner before still counts for that miner. The coinbase half
//! it gets already holds the channel's extranonce prefix and the number of the
//! turn, so a miner whose job is given out twice gets new work the second
//! time.

use super::channel::{CurrentJob, EXTRANONCE_SIZE, Solution};
use bitcoin::hex::{DisplayHex, FromHex};
use serde_json::{Value, json};
use std::collections::VecDeque;

/// The version bits a device may roll (BIP 320).
pub(crate) const VERSION_ROLLING_MASK: u32 = 0x1fff_e000;

/// Bytes of the extranonce that hold the number of the turn.
const TURN_SIZE: usize = 2;

/// Bytes a device rolls, `extranonce2` in Stratum V1.
const EXTRANONCE2_SIZE: usize = 4;

/// The part of the extranonce a device is told when it subscribes. The
/// channel's own prefix already keeps the miners apart.
const EXTRANONCE1: [u8; EXTRANONCE_SIZE - TURN_SIZE - EXTRANONCE2_SIZE] = [0; 2];

/// Jobs kept for solutions that come after their turn.
const KEPT_JOBS: usize = 64;

/// A job the device was given for one turn.
#[derive(Debug)]
struct GivenJob {
    turn: u32,
    miner: usize,
    job: CurrentJob,
}

/// What one line from the device leads to.
#[derive(Debug, Default)]
pub(crate) struct Answer {
    /// Messages to send back, in order.
    pub(crate) messages: Vec<Value>,
    /// What the device found, and for which miner.
    pub(crate) found: Option<(usize, Solution)>,
}

impl Answer {
    fn result(id: &Value, result: Value) -> Self {
        Self {
            messages: vec![json!({"id": id, "result": result, "error": null})],
            found: None,
        }
    }

    fn refused(id: &Value, code: u32, reason: &str) -> Self {
        Self {
            messages: vec![json!({"id": id, "result": null, "error": [code, reason, null]})],
            found: None,
        }
    }
}

/// One connected device.
#[derive(Debug)]
pub(crate) struct Device {
    difficulty: f64,
    /// The version bits it rolls, none until it asks.
    version_mask: u32,
    subscribed: bool,
    authorized: bool,
    /// Turns given to it so far.
    turns: u32,
    /// The newest jobs, the oldest first.
    jobs: VecDeque<GivenJob>,
}

impl Device {
    pub(crate) fn new(difficulty: f64) -> Self {
        Self {
            difficulty,
            version_mask: 0,
            subscribed: false,
            authorized: false,
            turns: 0,
            jobs: VecDeque::with_capacity(KEPT_JOBS),
        }
    }

    /// Whether it can take a job.
    pub(crate) fn is_ready(&self) -> bool {
        self.subscribed && self.authorized
    }

    /// Answer one line from the device.
    pub(crate) fn answer(&mut self, line: &str) -> Answer {
        let request: Value = serde_json::from_str(line).unwrap_or_default();
        let id = &request["id"];
        let parameters = &request["params"];
        match request["method"].as_str() {
            Some("mining.configure") => Answer::result(id, self.configure(parameters)),
            Some("mining.subscribe") => {
                self.subscribed = true;
                Answer::result(
                    id,
                    json!([
                        [["mining.set_difficulty", "1"], ["mining.notify", "1"]],
                        EXTRANONCE1.to_lower_hex_string(),
                        EXTRANONCE2_SIZE
                    ]),
                )
            }
            Some("mining.authorize") => {
                self.authorized = true;
                let mut answer = Answer::result(id, json!(true));
                answer.messages.push(json!({
                    "id": null,
                    "method": "mining.set_difficulty",
                    "params": [self.difficulty]
                }));
                answer
            }
            Some("mining.extranonce.subscribe") => Answer::result(id, json!(true)),
            Some("mining.submit") => self.submit(id, parameters),
            _ => Answer::refused(id, 20, "unknown method"),
        }
    }

    /// Answer `mining.configure` (BIP 310): version rolling within the mask
    /// is granted, and no other extension.
    fn configure(&mut self, parameters: &Value) -> Value {
        let mut result = serde_json::Map::new();
        for extension in parameters[0].as_array().into_iter().flatten() {
            if let Some(extension) = extension.as_str() {
                result.insert(extension.to_string(), json!(false));
            }
        }
        if result.contains_key("version-rolling") {
            let wanted = parameters[1]["version-rolling.mask"]
                .as_str()
                .and_then(|mask| u32::from_str_radix(mask, 16).ok())
                .unwrap_or(u32::MAX);
            self.version_mask = wanted & VERSION_ROLLING_MASK;
            result.insert("version-rolling".to_string(), json!(self.version_mask != 0));
            result.insert(
                "version-rolling.mask".to_string(),
                json!(format!("{:08x}", self.version_mask)),
            );
        }
        Value::Object(result)
    }

    /// Give the device `miner`'s `job` for the next turn: the
    /// `mining.notify` to send.
    pub(crate) fn notify(&mut self, miner: usize, job: CurrentJob) -> Value {
        self.turns = self.turns.wrapping_add(1);
        let new_block = self
            .jobs
            .back()
            .is_none_or(|given| given.job.work.prev_hash != job.work.prev_hash);
        let coinbase = &job.work.merkle_root;
        let mut before_extranonce = coinbase.before_extranonce.clone();
        before_extranonce.extend_from_slice(&turn_bytes(self.turns));
        let branches: Vec<String> = coinbase
            .merkle_path
            .iter()
            .map(|branch| branch.to_lower_hex_string())
            .collect();
        let notify = json!({
            "id": null,
            "method": "mining.notify",
            "params": [
                format!("{:08x}", self.turns),
                swap_words(job.work.prev_hash).to_lower_hex_string(),
                before_extranonce.to_lower_hex_string(),
                coinbase.after_extranonce.to_lower_hex_string(),
                branches,
                format!("{:08x}", job.work.version),
                format!("{:08x}", job.work.nbits),
                format!("{:08x}", job.ntime()),
                new_block
            ]
        });
        if self.jobs.len() == KEPT_JOBS {
            self.jobs.pop_front();
        }
        self.jobs.push_back(GivenJob {
            turn: self.turns,
            miner,
            job,
        });
        notify
    }

    /// Answer `mining.submit`: the device's worker name, job, extranonce2,
    /// time and nonce, and the version bits it rolled.
    fn submit(&self, id: &Value, parameters: &Value) -> Answer {
        let (Some(turn), Some(extranonce2), Some(ntime), Some(nonce)) = (
            hex_number(&parameters[1]),
            parameters[2]
                .as_str()
                .and_then(|text| <[u8; EXTRANONCE2_SIZE]>::from_hex(text).ok()),
            hex_number(&parameters[3]),
            hex_number(&parameters[4]),
        ) else {
            return Answer::refused(id, 20, "bad submission");
        };
        let Some(given) = self.jobs.iter().find(|given| given.turn == turn) else {
            return Answer::refused(id, 21, "job not found");
        };
        let mask = if given.job.work.merkle_root.version_rolling {
            self.version_mask
        } else {
            0
        };
        let rolled = hex_number(&parameters[5]).unwrap_or(0);
        let version = (given.job.work.version & !mask) | (rolled & mask);
        let solution = given
            .job
            .solution(extranonce(turn, extranonce2), version, ntime, nonce);
        if solution.difficulty < self.difficulty {
            return Answer::refused(id, 23, "low difficulty share");
        }
        let mut answer = Answer::result(id, json!(true));
        answer.found = Some((given.miner, solution));
        answer
    }
}

/// The bytes that hold the number of the turn.
fn turn_bytes(turn: u32) -> [u8; TURN_SIZE] {
    [(turn >> 8) as u8, turn as u8]
}

/// The whole extranonce of a solution found in `turn`.
fn extranonce(turn: u32, extranonce2: [u8; EXTRANONCE2_SIZE]) -> [u8; EXTRANONCE_SIZE] {
    let mut extranonce = [0; EXTRANONCE_SIZE];
    extranonce[..TURN_SIZE].copy_from_slice(&turn_bytes(turn));
    extranonce[TURN_SIZE..TURN_SIZE + EXTRANONCE1.len()].copy_from_slice(&EXTRANONCE1);
    extranonce[TURN_SIZE + EXTRANONCE1.len()..].copy_from_slice(&extranonce2);
    extranonce
}

/// A previous block hash as `mining.notify` writes it: the bytes of every
/// four turned around.
fn swap_words(mut hash: [u8; 32]) -> [u8; 32] {
    for word in hash.as_chunks_mut::<4>().0 {
        word.reverse();
    }
    hash
}

/// A number a device writes as eight hex digits.
fn hex_number(value: &Value) -> Option<u32> {
    u32::from_str_radix(value.as_str()?, 16).ok()
}
