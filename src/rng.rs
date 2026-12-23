//! A tiny shared PRNG (SplitMix64) for shuffling — variety, not cryptography,
//! so no `rand` dependency is needed. Used by the home "fresh finds" picker
//! and by playback shuffle.

use std::sync::atomic::{AtomicU64, Ordering};

/// Bumped on every entropy seed so back-to-back calls diverge even when they
/// land on the same clock tick.
static TICK: AtomicU64 = AtomicU64::new(0);

/// SplitMix64 — a small, well-distributed PRNG.
pub struct Rng(pub u64);

impl Rng {
    /// Seed from sub-second clock entropy, the per-call counter and the pid,
    /// so rapid calls and separate processes both pick differently.
    pub fn from_entropy() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let tick = TICK.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        Self(nanos ^ tick.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ pid.rotate_left(32))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform integer in `0..bound` (rejection sampling, no modulo bias).
    pub fn below(&mut self, bound: u64) -> u64 {
        debug_assert!(bound > 0);
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let value = self.next_u64();
            if value >= threshold {
                return value % bound;
            }
        }
    }

    /// Fisher–Yates shuffle, in place.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i as u64 + 1) as usize;
            items.swap(i, j);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shuffle_is_a_permutation_and_reorders() {
        let original: Vec<u32> = (0..64).collect();
        let mut shuffled = original.clone();
        let mut rng = Rng(42);
        rng.shuffle(&mut shuffled);
        let mut sorted = shuffled.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, original, "shuffle must keep every element");
        assert_ne!(shuffled, original, "a 64-item shuffle should reorder");
    }

    #[test]
    fn shuffle_handles_tiny_slices() {
        let mut empty: [u8; 0] = [];
        Rng(7).shuffle(&mut empty);
        let mut one = [1u8];
        Rng(7).shuffle(&mut one);
        assert_eq!(one, [1]);
    }

    #[test]
    fn entropy_seeds_differ_between_calls() {
        assert_ne!(Rng::from_entropy().0, Rng::from_entropy().0);
    }

    #[test]
    fn below_stays_in_range() {
        let mut rng = Rng(1234);
        for bound in [1u64, 2, 7, 80] {
            for _ in 0..100 {
                assert!(rng.below(bound) < bound);
            }
        }
    }
}
