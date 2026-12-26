// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Structured report emitted by the out-of-band regtest lab harness.

use crate::error::{ToolError, ToolResult};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

/// Result of a single regtest lab experiment.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExperimentRecord {
    pub name: String,
    pub passed: bool,
    pub duration_ms: u64,
    pub metrics: BTreeMap<String, serde_json::Value>,
    pub note: String,
}

impl ExperimentRecord {
    /// Record a passing experiment with measured metrics and a short note.
    pub fn passed(
        name: &str,
        duration_ms: u64,
        metrics: BTreeMap<String, serde_json::Value>,
        note: impl Into<String>,
    ) -> Self {
        Self {
            name: name.to_string(),
            passed: true,
            duration_ms,
            metrics,
            note: note.into(),
        }
    }

    /// Record a failed experiment with its error reason.
    pub fn failed(name: &str, duration_ms: u64, error: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            passed: false,
            duration_ms,
            metrics: BTreeMap::new(),
            note: error.into(),
        }
    }
}

/// Complete report across all lab experiments.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LabReport {
    pub node_version: String,
    pub upgrade_2027: bool,
    /// The target time of the blocks the experiments ran on, as the node
    /// gives it: 60 with one-minute blocks, 600 without.
    pub block_interval_secs: i64,
    pub experiments: Vec<ExperimentRecord>,
}

impl LabReport {
    /// Whether every recorded experiment passed.
    pub fn all_passed(&self) -> bool {
        !self.experiments.is_empty() && self.experiments.iter().all(|record| record.passed)
    }

    /// Count of passing experiments.
    pub fn passed_count(&self) -> usize {
        self.experiments
            .iter()
            .filter(|record| record.passed)
            .count()
    }

    /// Format the report as a plain ASCII summary table.
    pub fn format_table(&self) -> String {
        let mut text = String::new();
        let _ = writeln!(
            text,
            "Out-of-band lab report: {} (upgrade_2027={}, {} s blocks, {}/{} passed)",
            self.node_version,
            self.upgrade_2027,
            self.block_interval_secs,
            self.passed_count(),
            self.experiments.len()
        );
        let _ = writeln!(
            text,
            "{:<40} {:<6} {:>8}  Summary",
            "Experiment", "State", "Time ms"
        );
        for record in &self.experiments {
            let state = if record.passed { "PASS" } else { "FAIL" };
            let _ = writeln!(
                text,
                "{:<40} {:<6} {:>8}  {}",
                record.name, state, record.duration_ms, record.note
            );
            for (metric, value) in &record.metrics {
                let _ = writeln!(text, "    {metric}: {value}");
            }
        }
        text
    }

    /// Write the report as pretty-printed JSON to `path`.
    pub fn write_json(&self, path: &Path) -> ToolResult<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|source| ToolError::io("create report directory", parent, source))?;
        }
        let encoded = serde_json::to_string_pretty(self).map_err(|source| ToolError::Json {
            origin: "out_of_band_lab report".to_string(),
            source,
        })?;
        fs::write(path, format!("{encoded}\n"))
            .map_err(|source| ToolError::io("write report", path, source))
    }
}
