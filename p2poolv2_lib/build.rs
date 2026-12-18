// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Records the commit the library is built from as `P2POOL_GIT_COMMIT`, for
//! `p2poolv2_lib::VERSION`.
//!
//! The environment variable `P2POOL_GIT_COMMIT` wins when set, so a build
//! without the repository's `.git`, such as the Docker image, can name its
//! commit (`--build-arg P2POOL_GIT_COMMIT=...`). Otherwise the commit is
//! `git rev-parse --short=12 HEAD`, and `unknown` without git. Every build
//! of a tag once called itself by the crate version alone, and a release
//! rebuilt on the same tag could not be told from the one before.

use std::path::Path;
use std::process::Command;

/// The trimmed output of `git args`, or None when git fails or prints
/// nothing.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn main() {
    println!("cargo:rerun-if-env-changed=P2POOL_GIT_COMMIT");
    let configured = std::env::var("P2POOL_GIT_COMMIT")
        .ok()
        .map(|commit| commit.trim().to_string())
        .filter(|commit| !commit.is_empty());
    let commit = match configured {
        Some(commit) => commit.chars().take(12).collect(),
        None => {
            // Rebuild when the checked-out commit moves: HEAD of this
            // worktree, and the ref of the branch it has checked out. Only
            // that branch is watched, not every branch, so a commit on
            // another worktree's branch does not rebuild this one. Only
            // paths that exist are named, as cargo reruns a build script
            // on every build for a path it cannot find.
            let mut watched = Vec::new();
            if let Some(git_dir) = git(&["rev-parse", "--absolute-git-dir"]) {
                watched.push(format!("{git_dir}/HEAD"));
            }
            if let Some(common_dir) =
                git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
            {
                if let Some(branch_ref) = git(&["symbolic-ref", "-q", "HEAD"]) {
                    watched.push(format!("{common_dir}/{branch_ref}"));
                }
                watched.push(format!("{common_dir}/packed-refs"));
            }
            for path in watched.iter().filter(|path| Path::new(path).exists()) {
                println!("cargo:rerun-if-changed={path}");
            }
            git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".to_string())
        }
    };
    println!("cargo:rustc-env=P2POOL_GIT_COMMIT={commit}");
}
