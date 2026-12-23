// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A process's processor time and memory, read from `/proc`.

use crate::{ToolError, ToolResult};

/// `/proc/<pid>/stat` counts time in hundredths of a second on every Linux
/// architecture (`USER_HZ`).
const TICKS_PER_SECOND: f64 = 100.0;

/// What a process has used so far.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ProcessStats {
    /// Processor time of all its threads, user and system.
    pub(crate) cpu_seconds: f64,
    /// Memory resident now.
    pub(crate) resident_kib: u64,
    /// The most memory it ever had resident.
    pub(crate) peak_kib: u64,
}

impl ProcessStats {
    pub(crate) fn read(pid: u32) -> ToolResult<Self> {
        let read = |name: &str| {
            let path = format!("/proc/{pid}/{name}");
            std::fs::read_to_string(&path).map_err(|source| ToolError::Io {
                context: format!("cannot read {path}"),
                source,
            })
        };
        Self::parse(&read("stat")?, &read("status")?)
            .ok_or_else(|| ToolError::message(format!("cannot understand /proc/{pid}")))
    }

    /// From the text of `stat` and `status`. The command name in `stat` is in
    /// parentheses and may hold spaces, so fields count from the last `)`:
    /// user and system time are the 12th and 13th after it.
    pub(crate) fn parse(stat: &str, status: &str) -> Option<Self> {
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
        let user: f64 = fields.next()?.parse().ok()?;
        let system: f64 = fields.next()?.parse().ok()?;
        let kib = |name: &str| -> Option<u64> {
            let line = status.lines().find_map(|line| line.strip_prefix(name))?;
            line.split_whitespace().next()?.parse().ok()
        };
        Some(Self {
            cpu_seconds: (user + system) / TICKS_PER_SECOND,
            resident_kib: kib("VmRSS:")?,
            peak_kib: kib("VmHWM:")?,
        })
    }
}
