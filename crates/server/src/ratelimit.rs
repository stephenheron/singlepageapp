//! In-process token-bucket rate limiter, keyed `<category>:<client ip>:<site>`
//! (the client IP from [`crate::proxy`]). A per-process backstop against one visitor
//! hammering the expensive routes, not a distributed quota. Applied (in
//! [`crate::app`]) to every `/__fn` request (`fn`) and to PUT/DELETE on `/__kv`
//! and `/__me/kv` (`write`).
//!
//! Buckets are created full, refill continuously at `rps` up to `burst`, and
//! cost one token per request.
//!
//! Memory: buckets idle for 10 minutes (by then they have
//! refilled, so dropping them is lossless) are pruned at most every 5 minutes.
//! The map is also hard-bounded: past [`MAX_BUCKETS`] entries or
//! [`MAX_KEY_BYTES`] of keys, the idle buckets go first and then the least recently
//! used eighth. An evicted client starts again with a full bucket, so under
//! that pressure the limiter errs towards allowing.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use axum::http::{StatusCode, header};

use crate::config::RateLimit;
use crate::http::{self, Res};

const PRUNE_INTERVAL_MS: f64 = 5.0 * 60_000.0;
const IDLE_MS: f64 = 10.0 * 60_000.0;
/// Hard cap on the number of buckets.
pub const MAX_BUCKETS: usize = 100_000;
/// Hard cap on the total length of bucket keys.
pub const MAX_KEY_BYTES: usize = 16 * 1024 * 1024;

/// Which bucket family a request draws from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// `/__fn/*`: each request drives a sandbox run.
    Fn,
    /// `/__kv` and `/__me/kv` mutations.
    Write,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Fn => "fn",
            Category::Write => "write",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    /// Milliseconds since the limiter's epoch.
    ts: f64,
}

#[derive(Debug, Default)]
struct Buckets {
    map: HashMap<String, Bucket>,
    key_bytes: usize,
    last_prune: f64,
}

impl Buckets {
    fn remove_where(&mut self, mut drop: impl FnMut(&Bucket) -> bool) {
        let mut freed = 0;
        self.map.retain(|k, b| {
            let gone = drop(b);
            if gone {
                freed += k.len();
            }
            !gone
        });
        self.key_bytes -= freed;
    }

    fn over(&self, extra_key: usize) -> bool {
        self.map.len() >= MAX_BUCKETS || self.key_bytes + extra_key > MAX_KEY_BYTES
    }

    /// Make room for one more key of `len` bytes.
    fn make_room(&mut self, now: f64, len: usize) {
        if !self.over(len) {
            return;
        }
        self.remove_where(|b| now - b.ts > IDLE_MS);
        while self.over(len) && !self.map.is_empty() {
            // Evict the least recently used eighth (at least one).
            let mut ts: Vec<f64> = self.map.values().map(|b| b.ts).collect();
            let n = (ts.len() / 8).max(1);
            let (_, cutoff, _) = ts.select_nth_unstable_by(n - 1, f64::total_cmp);
            let cutoff = *cutoff;
            self.remove_where(|b| b.ts <= cutoff);
        }
    }
}

/// The token buckets (`allow` in the TS, with its module state).
#[derive(Debug)]
pub struct RateLimiter {
    epoch: Instant,
    buckets: Mutex<Buckets>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        RateLimiter::new()
    }
}

impl RateLimiter {
    pub fn new() -> RateLimiter {
        RateLimiter {
            epoch: Instant::now(),
            buckets: Mutex::new(Buckets::default()),
        }
    }

    /// Milliseconds since this limiter was created (monotonic).
    pub fn now_ms(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() * 1000.0
    }

    /// Consume one token from `key`'s bucket (refilling at `limit.rps`/s up
    /// to `limit.burst`). True = allowed. `now` is milliseconds on this
    /// limiter's clock.
    pub fn allow_at(&self, key: &str, limit: RateLimit, now: f64) -> bool {
        let (rps, burst) = (limit.rps, f64::from(limit.burst));
        let mut g = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if now - g.last_prune >= PRUNE_INTERVAL_MS {
            g.last_prune = now;
            g.remove_where(|b| now - b.ts > IDLE_MS);
        }
        if !g.map.contains_key(key) {
            g.make_room(now, key.len());
            g.key_bytes += key.len();
            g.map.insert(
                key.to_owned(),
                Bucket {
                    tokens: burst,
                    ts: now,
                },
            );
        }
        let Some(b) = g.map.get_mut(key) else {
            return true;
        };
        b.tokens = burst.min(b.tokens + ((now - b.ts) / 1000.0) * rps);
        b.ts = now;
        if b.tokens < 1.0 {
            return false;
        }
        b.tokens -= 1.0;
        true
    }

    pub fn allow(&self, key: &str, limit: RateLimit) -> bool {
        self.allow_at(key, limit, self.now_ms())
    }

    /// Number of live buckets (tests).
    pub fn len(&self) -> usize {
        self.buckets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The 429: the JSON error, `retry-after: 1`.
pub fn limited_response() -> Res {
    let mut res = http::json(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"error":"rate limited"}"#.to_owned(),
    );
    res.headers_mut().insert(
        header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("1"),
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lim(rps: f64, burst: u32) -> RateLimit {
        RateLimit { rps, burst }
    }

    #[test]
    fn burst_then_refill() {
        let rl = RateLimiter::new();
        for _ in 0..3 {
            assert!(rl.allow_at("k", lim(1.0, 3), 0.0));
        }
        assert!(!rl.allow_at("k", lim(1.0, 3), 0.0));
        assert!(!rl.allow_at("k", lim(1.0, 3), 500.0)); // half a token
        assert!(rl.allow_at("k", lim(1.0, 3), 1000.0)); // 0.5 + 0.5 = 1
        assert!(!rl.allow_at("k", lim(1.0, 3), 1000.0));
        // Capped at burst after a long idle.
        assert!(rl.allow_at("k", lim(1.0, 3), 100_000.0));
        assert!(rl.allow_at("k", lim(1.0, 3), 100_000.0));
        assert!(rl.allow_at("k", lim(1.0, 3), 100_000.0));
        assert!(!rl.allow_at("k", lim(1.0, 3), 100_000.0));
        // Keys are independent.
        assert!(rl.allow_at("other", lim(1.0, 3), 100_000.0));
    }

    #[test]
    fn fractional_rates_refill_slowly() {
        let rl = RateLimiter::new();
        let half = lim(0.5, 1);
        assert!(rl.allow_at("k", half, 0.0));
        assert!(!rl.allow_at("k", half, 1000.0));
        assert!(rl.allow_at("k", half, 2000.0));
    }

    #[test]
    fn idle_buckets_are_pruned() {
        let rl = RateLimiter::new();
        rl.allow_at("old", lim(1.0, 1), 0.0);
        // A prune runs here, but "old" has only been idle 5 minutes.
        rl.allow_at("young", lim(1.0, 1), PRUNE_INTERVAL_MS);
        assert_eq!(rl.len(), 2);
        // The next prune (5 minutes later) drops buckets idle > 10 min.
        rl.allow_at("x", lim(1.0, 1), IDLE_MS + 1.0);
        let g = rl.buckets.lock().expect("lock");
        assert!(!g.map.contains_key("old"));
        assert!(g.map.contains_key("young"));
        assert_eq!(g.key_bytes, "young".len() + "x".len());
    }

    #[test]
    fn bounded_by_count_and_key_bytes() {
        let rl = RateLimiter::new();
        for i in 0..MAX_BUCKETS + 10 {
            rl.allow_at(&format!("k{i}"), lim(1.0, 1), i as f64);
        }
        assert!(rl.len() <= MAX_BUCKETS);
        {
            let g = rl.buckets.lock().expect("lock");
            // The most recent keys survive; the oldest went first.
            assert!(g.map.contains_key(&format!("k{}", MAX_BUCKETS + 9)));
            assert!(!g.map.contains_key("k0"));
        }
        let rl = RateLimiter::new();
        let big = "x".repeat(1024 * 1024);
        for i in 0..40 {
            rl.allow_at(&format!("{i}:{big}"), lim(1.0, 1), i as f64);
        }
        let g = rl.buckets.lock().expect("lock");
        assert!(g.key_bytes <= MAX_KEY_BYTES);
        assert_eq!(g.key_bytes, g.map.keys().map(String::len).sum::<usize>());
    }

    #[test]
    fn limited_shape() {
        let r = limited_response();
        assert_eq!(r.status(), 429);
        assert_eq!(r.headers()["content-type"], "application/json");
        assert_eq!(r.headers()["retry-after"], "1");
    }
}
