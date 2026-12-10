//! Domain-separated SplitMix64 PRNG streams for deterministic simulation.

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Compute deterministic 64-bit FNV-1a hash of a domain tag.
pub fn fnv1a64(domain: &str) -> u64 {
    let mut h = FNV_OFFSET;
    for &b in domain.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Deterministic SplitMix64 PRNG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DstRng(u64);

impl DstRng {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Derive an independent domain stream (`seed ^ fnv1a64(domain)` + 4 warmup rounds).
    pub fn for_domain(seed: u64, domain: &str) -> Self {
        let mut rng = Self(seed ^ fnv1a64(domain));
        for _ in 0..4 {
            let _ = rng.next_u64();
        }
        rng
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn range(&mut self, n: u64) -> u64 {
        if n <= 1 { 0 } else { self.next_u64() % n }
    }

    pub fn bps(&mut self, p: u64) -> bool {
        self.range(10_000) < p
    }
}

pub(super) struct DstDomainRngs {
    pub(super) clock: DstRng,
    pub(super) market: DstRng,
    pub(super) ws: DstRng,
    pub(super) resting: DstRng,
    pub(super) submit: DstRng,
    pub(super) crash: DstRng,
}

impl DstDomainRngs {
    pub(super) fn from_seed(seed: u64) -> Self {
        Self {
            clock: DstRng::for_domain(seed, "dst:clock"),
            market: DstRng::for_domain(seed, "dst:market"),
            ws: DstRng::for_domain(seed, "dst:ws"),
            resting: DstRng::for_domain(seed, "dst:resting"),
            submit: DstRng::for_domain(seed, "dst:submit"),
            crash: DstRng::for_domain(seed, "dst:crash"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certain_and_impossible_events_still_consume_one_draw() {
        let mut disabled = DstRng::new(42);
        let mut enabled = disabled;
        let mut sampled = disabled;
        assert!(!disabled.bps(0));
        assert!(enabled.bps(10_000));
        sampled.bps(500);
        assert_eq!(disabled, enabled);
        assert_eq!(disabled, sampled);
    }
}
