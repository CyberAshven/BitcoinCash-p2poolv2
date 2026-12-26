// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The miners one ASIC mines for: their sizes, their addresses, and whose
//! turn it is.

use super::{Pool, SplitOptions};
use crate::{ToolError, ToolResult};
use bitcoin::hashes::{Hash, hash160};
use bitcoin::opcodes::all::{OP_CHECKSIG, OP_DROP, OP_DUP, OP_EQUALVERIFY, OP_HASH160};
use bitcoin::script::Builder;
use bitcoin::{Address, Network, PubkeyHash, ScriptBuf};
use p2poolv2_wallet::bch_share::{BchShareAddress, BchShareNetwork, encode_payout_address};
use std::str::FromStr;

/// Miners of one size. `40x0.7` is forty miners that each have 0.7 parts of
/// the hashrate; the parts of all groups together need not make 100.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MinerGroup {
    pub count: u32,
    pub part: f64,
}

impl FromStr for MinerGroup {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let refused = || format!("'{text}' is not <count>x<part>, such as 40x0.7");
        let (count, part) = text.split_once('x').ok_or_else(refused)?;
        let count = count.parse::<u32>().map_err(|_| refused())?;
        let part = part.parse::<f64>().map_err(|_| refused())?;
        if count == 0 || !part.is_finite() || part <= 0.0 {
            return Err(refused());
        }
        Ok(Self { count, part })
    }
}

/// One miner the ASIC mines for.
#[derive(Clone, Debug)]
pub(crate) struct Miner {
    pub(crate) number: u32,
    /// Its part of the hashrate, of 1.
    pub(crate) part: f64,
    pub(crate) payout_address: String,
    pub(crate) share_address: String,
    /// The node it mines on.
    pub(crate) pool: Pool,
}

impl Miner {
    /// The channel's `user_identity`.
    pub(crate) fn user_identity(&self) -> String {
        format!(
            "{}.split{},p2p={}",
            self.payout_address, self.number, self.share_address
        )
    }
}

/// The miners of every group in `options`, dealt to its pools in turn, so
/// that each pool gets miners of every size.
pub(crate) fn miners(options: &SplitOptions) -> ToolResult<Vec<Miner>> {
    if options.pools.is_empty() {
        return Err(ToolError::message("no pool to mine on"));
    }
    let all_parts: f64 = options
        .groups
        .iter()
        .map(|group| f64::from(group.count) * group.part)
        .sum();
    options
        .groups
        .iter()
        .flat_map(|group| (0..group.count).map(|_| group.part / all_parts))
        .zip(0u32..)
        .zip(options.pools.iter().cycle())
        .map(|((part, number), pool)| {
            Ok(Miner {
                number,
                part,
                payout_address: payout_address(number, options.network, options.payout_key_hash)?,
                share_address: BchShareAddress::new(options.network, nobodys_key_hash(number))
                    .encode(),
                pool: pool.clone(),
            })
        })
        .collect()
}

/// A key hash for miner `number` made from its number. No key is made, so
/// nobody can spend what is paid to it.
fn nobodys_key_hash(number: u32) -> [u8; 20] {
    hash160::Hash::hash(format!("p2poolv2 asic_split miner {number}").as_bytes()).to_byte_array()
}

/// The payout address of miner `number`: with `payout_key_hash` the P2SH
/// address of [`payout_script`], which that key spends, and otherwise a P2PKH
/// address nobody can spend from.
fn payout_address(
    number: u32,
    network: BchShareNetwork,
    payout_key_hash: Option<[u8; 20]>,
) -> ToolResult<String> {
    // The network only picks the CashAddr prefix, below.
    let address = match payout_key_hash {
        Some(key_hash) => Address::p2sh(&payout_script(number, key_hash), Network::Regtest)
            .map_err(|error| ToolError::message(error.to_string()))?,
        None => Address::p2pkh(
            PubkeyHash::from_byte_array(nobodys_key_hash(number)),
            Network::Regtest,
        ),
    };
    encode_payout_address(address, network).map_err(|error| ToolError::message(error.to_string()))
}

/// The P2SH script that pays miner `number`: the number, dropped, then the
/// P2PKH script of `key_hash`. The number gives every miner an address of its
/// own, and one key spends them all.
pub(crate) fn payout_script(number: u32, key_hash: [u8; 20]) -> ScriptBuf {
    Builder::new()
        .push_int(i64::from(number))
        .push_opcode(OP_DROP)
        .push_opcode(OP_DUP)
        .push_opcode(OP_HASH160)
        .push_slice(key_hash)
        .push_opcode(OP_EQUALVERIFY)
        .push_opcode(OP_CHECKSIG)
        .into_script()
}

/// Whose turn it is.
///
/// At each turn every miner is credited its part and the one with the most
/// credit mines, for which it pays one whole turn. The turns of a miner are
/// thereby spread evenly, and it is never more than one turn away from its
/// part of all turns.
#[derive(Debug)]
pub(crate) struct Turns {
    parts: Vec<f64>,
    credits: Vec<f64>,
}

impl Turns {
    pub(crate) fn new(parts: Vec<f64>) -> Self {
        let credits = vec![0.0; parts.len()];
        Self { parts, credits }
    }

    /// The miner whose turn is next, of those that `can_mine`. One that
    /// cannot gets no credit meanwhile, so it does not take many turns in a
    /// row when it is back. `None` when none can.
    pub(crate) fn next(&mut self, can_mine: impl Fn(usize) -> bool) -> Option<usize> {
        let mut turn = 0.0;
        let mut next: Option<usize> = None;
        for miner in (0..self.parts.len()).filter(|miner| can_mine(*miner)) {
            turn += self.parts[miner];
            self.credits[miner] += self.parts[miner];
            if next.is_none_or(|next| self.credits[miner] > self.credits[next]) {
                next = Some(miner);
            }
        }
        if let Some(next) = next {
            self.credits[next] -= turn;
        }
        next
    }
}
