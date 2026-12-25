//! Token buckets, for requests per peer and for bytes per second.

use fract_core::PeerId;
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Bucket {
    capacity: f64,
    per_sec: f64,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    pub fn new(capacity: f64, per_sec: f64) -> Self {
        Self { capacity, per_sec, tokens: capacity, at: Instant::now() }
    }

    fn refill(&mut self) {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f64() * self.per_sec).min(self.capacity);
        self.at = now;
    }

    pub fn try_take(&mut self, n: f64) -> bool {
        self.refill();
        if self.tokens >= n {
            self.tokens -= n;
            true
        } else {
            false
        }
    }

    /// Take `n`, going into debt, and say how long to wait to repay it.
    pub fn take(&mut self, n: f64) -> Duration {
        self.refill();
        self.tokens -= n;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.per_sec)
        }
    }

    fn idle(&mut self) -> bool {
        self.refill();
        self.tokens >= self.capacity
    }
}

/// One bucket per peer. A new identity gets a new bucket, so this limits careless
/// and buggy peers, not a determined Sybil; connection limits bound those.
#[derive(Debug)]
pub struct PeerLimiter {
    capacity: f64,
    per_sec: f64,
    peers: HashMap<PeerId, Bucket>,
}

impl PeerLimiter {
    pub fn new(capacity: f64, per_sec: f64) -> Self {
        Self { capacity, per_sec, peers: HashMap::new() }
    }

    pub fn allow(&mut self, peer: &PeerId) -> bool {
        if self.peers.len() > 10_000 {
            self.prune();
        }
        let (c, r) = (self.capacity, self.per_sec);
        self.peers.entry(*peer).or_insert_with(|| Bucket::new(c, r)).try_take(1.0)
    }

    pub fn prune(&mut self) {
        self.peers.retain(|_, b| !b.idle());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bucket_limits_and_recovers() {
        let mut b = Bucket::new(2.0, 1000.0);
        assert!(b.try_take(1.0) && b.try_take(1.0));
        assert!(b.take(10.0) > Duration::ZERO);
    }
}
