// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A rate limit on what peers send: so many at once, and so many a second
//! after that.

/// Milli-tokens in one token.
const MILLIS_PER_TOKEN: u64 = 1_000;

/// A token bucket, in milli-tokens.
#[derive(Debug, Clone, Copy)]
pub struct TokenBucket {
    per_second: u64,
    burst: u64,
    milli_tokens: u64,
    refilled_at_millis: u64,
}

impl TokenBucket {
    /// A bucket holding `burst` tokens at `now_millis`, which refills by
    /// `per_second` tokens a second up to `burst`.
    pub fn full(per_second: u64, burst: u64, now_millis: u64) -> Self {
        Self {
            per_second,
            burst,
            milli_tokens: burst * MILLIS_PER_TOKEN,
            refilled_at_millis: now_millis,
        }
    }

    /// Take one token if there is one, after refilling for the time passed.
    pub fn try_take(&mut self, now_millis: u64) -> bool {
        let elapsed = now_millis.saturating_sub(self.refilled_at_millis);
        self.milli_tokens = self
            .milli_tokens
            .saturating_add(elapsed.saturating_mul(self.per_second))
            .min(self.burst * MILLIS_PER_TOKEN);
        self.refilled_at_millis = self.refilled_at_millis.max(now_millis);
        if self.milli_tokens < MILLIS_PER_TOKEN {
            return false;
        }
        self.milli_tokens -= MILLIS_PER_TOKEN;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many tokens `bucket` gives at `now_millis`.
    fn taken(bucket: &mut TokenBucket, now_millis: u64) -> usize {
        std::iter::from_fn(|| bucket.try_take(now_millis).then_some(())).count()
    }

    #[test]
    fn a_bucket_gives_its_burst_and_then_its_rate() {
        let mut bucket = TokenBucket::full(10, 5, 1_000);
        assert_eq!(taken(&mut bucket, 1_000), 5);
        // A tenth of a second for each token after that.
        assert_eq!(taken(&mut bucket, 1_099), 0);
        assert_eq!(taken(&mut bucket, 1_100), 1);
        assert_eq!(taken(&mut bucket, 1_300), 2);
        // Never more than the burst.
        assert_eq!(taken(&mut bucket, 60_000), 5);
    }

    #[test]
    fn a_clock_set_back_gives_nothing() {
        let mut bucket = TokenBucket::full(10, 1, 5_000);
        assert!(bucket.try_take(5_000));
        assert!(!bucket.try_take(1_000));
        assert!(!bucket.try_take(5_099));
        assert!(bucket.try_take(5_100));
    }
}
