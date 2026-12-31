//! Shared pure-Rust zero-dependency statistical distribution, extreme-value null, and portable
//! deterministic PRNG primitives for walk-forward promotion (`Milestone 30A`) and combinatorial
//! purged cross-validation (`Milestone 31A`).

/// Standard normal CDF `Phi(x)` via Abramowitz & Stegun 7.1.26 (`|err| < 1.5e-7`, strictly
/// monotone). Preserves `NaN` (fail-closed, never maps `NaN` to `1.0`).
#[must_use]
pub fn norm_cdf(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x.is_infinite() {
        return if x.is_sign_positive() { 1.0 } else { 0.0 };
    }
    if x <= -38.0 {
        return 0.0;
    }
    if x >= 38.0 {
        return 1.0;
    }
    let z = x.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.327_591_1 * z);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let erfc_z = poly * (-z * z).exp();
    let p = if x >= 0.0 {
        1.0 - 0.5 * erfc_z
    } else {
        0.5 * erfc_z
    };
    p.clamp(0.0, 1.0)
}

/// High-precision standard normal inverse CDF `Phi^{-1}(p)` via Acklam's rational approximation
/// (`|rel_err| < 1.15e-9` on `(0, 1)`). Returns `None` outside `(0, 1)` or on non-finite input.
#[must_use]
pub fn norm_inv_cdf(p: f64) -> Option<f64> {
    if !p.is_finite() || p <= 0.0 || p >= 1.0 {
        return None;
    }
    const A: [f64; 6] = [
        -3.969_683_028_665_376e+01,
        2.209_460_984_245_205e+02,
        -2.759_285_104_469_687e+02,
        1.383_577_518_672_69e+02,
        -3.066_479_806_614_716e+01,
        2.506_628_277_459_239e+00,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e+01,
        1.615_858_368_580_409e+02,
        -1.556_989_798_598_866e+02,
        6.680_131_188_771_972e+01,
        -1.328_068_155_288_572e+01,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-03,
        -3.223_964_580_411_365e-01,
        -2.400_758_277_161_838e+00,
        -2.549_732_539_343_734e+00,
        4.374_664_141_464_968e+00,
        2.938_163_982_698_783e+00,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-03,
        3.224_671_290_700_398e-01,
        2.445_134_137_142_996e+00,
        3.754_408_661_907_416e+00,
    ];
    const P_LOW: f64 = 0.02425;
    const P_HIGH: f64 = 1.0 - P_LOW;

    let z = if p < P_LOW {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= P_HIGH {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    };
    z.is_finite().then_some(z)
}

/// Expected maximum Sharpe ratio under the zero-skill null over `n_trials` trials with cross-trial
/// Sharpe standard deviation `sr_std` (Bailey & López de Prado 2014).
#[must_use]
pub fn expected_max_sharpe_null(n_trials: u64, sr_std: f64) -> Option<f64> {
    if !sr_std.is_finite() || sr_std < 0.0 {
        return None;
    }
    if n_trials <= 1 || sr_std == 0.0 {
        return Some(0.0);
    }
    let n = n_trials as f64;
    // Symmetry Phi^{-1}(1 - q) = -Phi^{-1}(q) avoids catastrophic cancellation near 1.0 for large N.
    let z1 = -norm_inv_cdf(1.0 / n)?;
    let z2 = -norm_inv_cdf(1.0 / (n * std::f64::consts::E))?;
    let sr0 =
        sr_std * ((1.0 - std::f64::consts::EULER_GAMMA) * z1 + std::f64::consts::EULER_GAMMA * z2);
    sr0.is_finite().then_some(sr0.max(0.0))
}

/// Portable deterministic SplitMix64 PRNG (identical bitstreams across 32-bit, `wasm32`, 64-bit).
pub(super) struct SplitMix64(pub(super) u64);

impl SplitMix64 {
    pub(super) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(super) fn next_index(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            return 0;
        }
        (self.next_u64() % (bound as u64)) as usize
    }
}

/// Linearly interpolated quantile on a non-empty pre-sorted slice.
pub(super) fn quantile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = q.clamp(0.0, 1.0) * ((sorted.len() - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = pos - (lo as f64);
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}
