//! Device tokens, per-token rate limiting, and audit-log helpers.
//!
//! Tokens are stored only as SHA-256 hex (ring::digest); the bearer token is
//! never written to disk. The rate limiter is a fixed-window counter per
//! device, mirroring the Python rate limit.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ring::digest;

use crate::store::Device;

/// SHA-256 of a token, hex encoded (lowercase), for storage/comparison.
pub fn token_hash(token: &str) -> String {
    let d = digest::digest(&digest::SHA256, token.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Constant-time-ish comparison of two hex hashes (length-equal inputs).
fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.as_bytes().iter().zip(b.as_bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Look up a device by bearer token. Returns the matching device, if any.
pub fn authenticate<'a>(devices: &'a [Device], token: &str) -> Option<&'a Device> {
    let hash = token_hash(token);
    devices
        .iter()
        .find(|d| constant_time_eq(&d.token_hash, &hash))
}

/// Fixed-window rate limiter: max requests per window per key.
pub struct RateLimiter {
    max_requests: u32,
    window: Duration,
    buckets: HashMap<String, (u64, Instant)>,
}

impl RateLimiter {
    pub fn new(max_requests: u32, window_secs: u64) -> Self {
        Self {
            max_requests,
            window: Duration::from_secs(window_secs),
            buckets: HashMap::new(),
        }
    }

    /// Returns true if the request is allowed, false if rate-limited.
    pub fn allow(&mut self, key: &str) -> bool {
        let now = Instant::now();
        let entry = self.buckets.entry(key.to_string()).or_insert((0, now));
        if now.duration_since(entry.1) >= self.window {
            entry.0 = 0;
            entry.1 = now;
        }
        entry.0 += 1;
        entry.0 <= self.max_requests as u64
    }

    /// Drop stale buckets so the map cannot grow unbounded.
    pub fn prune(&mut self) {
        let now = Instant::now();
        self.buckets.retain(|_, (_, start)| now.duration_since(*start) < self.window);
    }
}

/// Audit trail wrapper; appends to the store's events.jsonl.
pub struct Audit {
    pub store: Arc<crate::store::Store>,
}

impl Audit {
    pub fn new(store: Arc<crate::store::Store>) -> Self {
        Self { store }
    }

    pub fn log(&self, event: &str, detail: &str) {
        self.store.append_event(event, detail);
    }
}