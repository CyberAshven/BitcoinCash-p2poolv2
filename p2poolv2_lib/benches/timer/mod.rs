// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Times the benchmarks of this folder. Stable Rust has no harness for
//! benchmarks of its own, and what these need fits here.

use std::env;
use std::hint::black_box;
use std::time::{Duration, Instant};

/// How long a benchmark runs before its times count.
const WARM_UP: Duration = Duration::from_millis(500);

/// How long it runs after that, and the fewest samples to take in any case.
const MEASURE: Duration = Duration::from_secs(5);
const FEWEST_SAMPLES: usize = 10;

/// A function faster than this is run several times for each sample, so that
/// reading the clock does not count.
const SHORTEST_SAMPLE: Duration = Duration::from_micros(100);

/// A benchmark: its name and the function that times it under that name.
pub type Benchmark = (&'static str, fn(&str));

/// Runs `benchmarks`. With a word on the command line only those whose name
/// contains it: `cargo bench ... -- prune`. Cargo adds options of its own,
/// which begin with a dash.
pub fn run(benchmarks: &[Benchmark]) {
    let words: Vec<String> = env::args()
        .skip(1)
        .filter(|word| !word.starts_with('-'))
        .collect();
    for (name, benchmark) in benchmarks {
        if words.is_empty() || words.iter().any(|word| name.contains(word)) {
            benchmark(name);
        }
    }
}

/// Runs `function` over and over and prints how long one run takes.
pub fn time<T>(name: &str, mut function: impl FnMut() -> T) {
    let begin = Instant::now();
    let mut runs = 0;
    while runs == 0 || begin.elapsed() < WARM_UP {
        black_box(function());
        runs += 1;
    }
    let one_run = begin.elapsed() / runs;
    let runs = SHORTEST_SAMPLE
        .as_nanos()
        .div_ceil(one_run.as_nanos().max(1)) as u32;

    let mut samples = Vec::new();
    let begin = Instant::now();
    while samples.len() < FEWEST_SAMPLES || begin.elapsed() < MEASURE {
        let sample = Instant::now();
        for _ in 0..runs {
            black_box(function());
        }
        samples.push(sample.elapsed() / runs);
    }
    samples.sort_unstable();
    println!(
        "{name}: median {:.3?}, fastest {:.3?}, slowest {:.3?}, {} samples of {runs}",
        samples[samples.len() / 2],
        samples[0],
        samples[samples.len() - 1],
        samples.len(),
    );
}
