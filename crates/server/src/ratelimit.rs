//! In-process token-bucket rate limiter (`src/ratelimit.ts`), keyed
//! `<category>:<client ip>:<site>`. A per-process backstop against one visitor
//! hammering the expensive routes, not a distributed quota. Applied (in
//! [`crate::app`]) to every `/__fn` request (`fn`) and to PUT/DELETE on `/__kv`
//! and `/__me/kv` (`write`), exactly where `index.ts` applies it.
//!
//! Buckets are created full, refill continuously at `rps` up to `burst`, and
//! cost one token per request. The arithmetic follows the TS, including
//! JavaScript's NaN behaviour (a NaN rate or burst from a malformed env var
//! never denies).
//!
//! Memory: as in the TS, buckets idle for 10 minutes (by then they have
//! refilled, so dropping them is lossless) are pruned at most every 5 minutes.
//! Unlike the TS, the map is also hard-bounded: past [`MAX_BUCKETS`] entries or
//! [`MAX_KEY_BYTES`] of keys (a client controls the `X-Forwarded-For` text that
//! ends up in a key), the idle buckets go first and then the least recently
//! used eighth. An evicted client starts again with a full bucket, so under
//! that pressure the limiter errs towards allowing.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Instant;

use axum::http::{HeaderMap, StatusCode, header};

use crate::http::{self, Res};
use crate::js;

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

/// `Math.min`: NaN if either argument is NaN.
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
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

    /// Consume one token from `key`'s bucket (refilling at `rps`/s up to
    /// `burst`). True = allowed. `now` is milliseconds on this limiter's clock.
    pub fn allow_at(&self, key: &str, rps: f64, burst: f64, now: f64) -> bool {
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
        b.tokens = js_min(burst, b.tokens + ((now - b.ts) / 1000.0) * rps);
        b.ts = now;
        // `if (b.tokens < 1) return false`: NaN is never < 1.
        if b.tokens < 1.0 {
            return false;
        }
        b.tokens -= 1.0;
        true
    }

    pub fn allow(&self, key: &str, rps: f64, burst: f64) -> bool {
        self.allow_at(key, rps, burst, self.now_ms())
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

/// `isInternal`: loopback/private hops skipped when reading X-Forwarded-For.
/// Plain string prefixes, as in the TS.
pub fn is_internal(ip: &str) -> bool {
    // `/^172\.(1[6-9]|2\d|3[01])\./`
    let private_172 = ip
        .strip_prefix("172.")
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(second, _)| {
            second.len() == 2
                && second.bytes().all(|b| b.is_ascii_digit())
                && second.parse::<u8>().is_ok_and(|n| (16..=31).contains(&n))
        });
    ip.is_empty()
        || ip == "::1"
        || ip.starts_with("127.")
        || ip.starts_with("::ffff:127.")
        || ip.starts_with("10.")
        || ip.starts_with("192.168.")
        || private_172
        || ip.starts_with("fc")
        || ip.starts_with("fd")
}

/// `clientIp`: the rightmost non-internal `X-Forwarded-For` entry (what Caddy
/// saw; anything a client prepends is ignored), else the socket address, else
/// `"local"`.
pub fn client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    let values: Vec<String> = headers
        .get_all(header::HeaderName::from_static("x-forwarded-for"))
        .iter()
        .map(|v| v.as_bytes().iter().map(|&b| char::from(b)).collect())
        .collect();
    if !values.is_empty() {
        // `Headers.get` joins repeated headers with ", ".
        let joined = values.join(", ");
        if let Some(ip) = joined
            .split(',')
            .map(js::trim)
            .rev()
            .find(|p| !is_internal(p))
        {
            return ip.to_owned();
        }
    }
    match peer {
        Some(addr) => addr.ip().to_canonical().to_string(),
        None => "local".to_owned(),
    }
}

/// The 429 the TS sends: JSON body, `retry-after: 1`.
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
    use axum::http::HeaderValue;

    #[test]
    fn burst_then_refill() {
        let rl = RateLimiter::new();
        for _ in 0..3 {
            assert!(rl.allow_at("k", 1.0, 3.0, 0.0));
        }
        assert!(!rl.allow_at("k", 1.0, 3.0, 0.0));
        assert!(!rl.allow_at("k", 1.0, 3.0, 500.0)); // half a token
        assert!(rl.allow_at("k", 1.0, 3.0, 1000.0)); // 0.5 + 0.5 = 1
        assert!(!rl.allow_at("k", 1.0, 3.0, 1000.0));
        // Capped at burst after a long idle.
        assert!(rl.allow_at("k", 1.0, 3.0, 100_000.0));
        assert!(rl.allow_at("k", 1.0, 3.0, 100_000.0));
        assert!(rl.allow_at("k", 1.0, 3.0, 100_000.0));
        assert!(!rl.allow_at("k", 1.0, 3.0, 100_000.0));
        // Keys are independent.
        assert!(rl.allow_at("other", 1.0, 3.0, 100_000.0));
    }

    #[test]
    fn js_number_edge_cases() {
        let rl = RateLimiter::new();
        // NaN rate or burst (malformed env) never denies, as in the TS.
        for _ in 0..10 {
            assert!(rl.allow_at("nan-rps", f64::NAN, 1.0, 0.0));
            assert!(rl.allow_at("nan-burst", 1.0, f64::NAN, 0.0));
        }
        // A zero burst always denies.
        assert!(!rl.allow_at("zero", 100.0, 0.0, 0.0));
        assert!(!rl.allow_at("zero", 100.0, 0.0, 10_000.0));
        // A fractional burst below 1 denies; above lets one through.
        assert!(!rl.allow_at("frac", 0.0, 0.5, 0.0));
        assert!(rl.allow_at("frac2", 0.0, 1.5, 0.0));
        assert!(!rl.allow_at("frac2", 0.0, 1.5, 0.0));
    }

    #[test]
    fn idle_buckets_are_pruned() {
        let rl = RateLimiter::new();
        rl.allow_at("old", 1.0, 1.0, 0.0);
        // A prune runs here, but "old" has only been idle 5 minutes.
        rl.allow_at("young", 1.0, 1.0, PRUNE_INTERVAL_MS);
        assert_eq!(rl.len(), 2);
        // The next prune (5 minutes later) drops buckets idle > 10 min.
        rl.allow_at("x", 1.0, 1.0, IDLE_MS + 1.0);
        let g = rl.buckets.lock().expect("lock");
        assert!(!g.map.contains_key("old"));
        assert!(g.map.contains_key("young"));
        assert_eq!(g.key_bytes, "young".len() + "x".len());
    }

    #[test]
    fn bounded_by_count_and_key_bytes() {
        let rl = RateLimiter::new();
        for i in 0..MAX_BUCKETS + 10 {
            rl.allow_at(&format!("k{i}"), 1.0, 1.0, i as f64);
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
            rl.allow_at(&format!("{i}:{big}"), 1.0, 1.0, i as f64);
        }
        let g = rl.buckets.lock().expect("lock");
        assert!(g.key_bytes <= MAX_KEY_BYTES);
        assert_eq!(g.key_bytes, g.map.keys().map(String::len).sum::<usize>());
    }

    #[test]
    fn internal_hops() {
        for ip in [
            "",
            "::1",
            "127.0.0.1",
            "::ffff:127.0.0.1",
            "10.0.0.5",
            "192.168.1.1",
            "172.16.0.1",
            "172.31.255.255",
            "fd00::1",
            "fc00::1",
            "fdxyz",
        ] {
            assert!(is_internal(ip), "{ip:?}");
        }
        for ip in [
            "203.0.113.1",
            "172.15.0.1",
            "172.32.0.1",
            "172.1.0.1",
            "172.160.0.1",
            "::ffff:10.0.0.1",
            "fe80::1",
            "2001:db8::1",
            "1.2.3.4",
            "172.16",
        ] {
            assert!(!is_internal(ip), "{ip:?}");
        }
    }

    #[test]
    fn client_ip_rules() {
        let peer: SocketAddr = "[::ffff:127.0.0.1]:5000".parse().expect("addr");
        let ip = |xff: &[&str], peer: Option<SocketAddr>| {
            let mut h = HeaderMap::new();
            for v in xff {
                h.append("x-forwarded-for", HeaderValue::from_str(v).expect("hv"));
            }
            client_ip(&h, peer)
        };
        assert_eq!(ip(&[], Some(peer)), "127.0.0.1");
        assert_eq!(ip(&[], None), "local");
        assert_eq!(ip(&["203.0.113.5"], Some(peer)), "203.0.113.5");
        assert_eq!(ip(&["198.51.100.7, 203.0.113.5"], None), "203.0.113.5");
        assert_eq!(
            ip(
                &["203.0.113.5, 10.0.0.5, 127.0.0.1, 192.168.1.1, 172.16.0.1"],
                None
            ),
            "203.0.113.5"
        );
        assert_eq!(ip(&["10.1.1.1"], Some(peer)), "127.0.0.1");
        assert_eq!(ip(&["127.0.0.1, 192.168.0.9", " "], None), "local");
        assert_eq!(ip(&["fd00::1"], None), "local");
        // Repeated headers are joined: the last header's last entry wins.
        assert_eq!(ip(&["203.0.113.1", "203.0.113.2"], None), "203.0.113.2");
        assert_eq!(ip(&[" 2001:DB8::1 "], None), "2001:DB8::1");
        let v4: SocketAddr = "192.0.2.1:1".parse().expect("addr");
        assert_eq!(ip(&[], Some(v4)), "192.0.2.1");
    }

    #[test]
    fn limited_shape() {
        let r = limited_response();
        assert_eq!(r.status(), 429);
        assert_eq!(r.headers()["content-type"], "application/json");
        assert_eq!(r.headers()["retry-after"], "1");
    }
}
