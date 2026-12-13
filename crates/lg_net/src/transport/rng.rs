//! Two kinds of randomness, for two different jobs:
//!
//! - [`SimRng`]: a tiny **deterministic** generator (SplitMix64). Same seed = same sequence
//!   of numbers on every machine, so a network-simulator test that drops "random" packets
//!   drops the *same* packets on every run, and a failure can be reproduced.
//! - [`unpredictable_u64`]: values an attacker on the internet cannot guess, for the
//!   handshake salts. A deterministic generator would be a security hole here.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// SplitMix64: one `u64` of state, good statistical quality, trivially reproducible.
/// NOT for anything security related.
#[derive(Debug, Clone)]
pub struct SimRng(u64);

impl SimRng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    pub fn next_f64(&mut self) -> f64 {
        // Top 53 bits -> exactly representable f64 in [0, 1).
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// `true` with probability `p` (clamped to 0..=1).
    pub fn chance(&mut self, p: f64) -> bool {
        self.next_f64() < p
    }

    /// Uniform in `[-1, 1)`.
    pub fn next_signed(&mut self) -> f64 {
        self.next_f64() * 2.0 - 1.0
    }
}

/// A `u64` that is unpredictable from outside this process.
///
/// Uses only std: `RandomState` is seeded by the OS random source (it exists so attackers
/// cannot predict `HashMap` layouts), and SipHash keyed with those secret keys is a strong
/// pseudo-random function. We hash a process-wide counter plus the clock, so every call
/// gives a fresh value. Good enough for connection salts in a game; not a substitute for a
/// cryptographic RNG for key material.
pub fn unpredictable_u64() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    h.write_u64(nanos);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic() {
        let mut a = SimRng::new(42);
        let mut b = SimRng::new(42);
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
        let f = a.next_f64();
        assert!((0.0..1.0).contains(&f));
    }

    #[test]
    fn unpredictable_differs() {
        assert_ne!(unpredictable_u64(), unpredictable_u64());
    }
}
