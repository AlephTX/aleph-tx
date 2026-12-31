//! Shared pure-Rust zero-dependency statistical distribution, extreme-value null, Student-t /
//! Mertens tail p-value, harmonic factor, and portable deterministic PRNG primitives for
//! walk-forward promotion (`M30A`), purged CSCV/PBO (`M31A`), and multi-hypothesis FWER/FDR
//! (`M34A`).

const MIN_STD_EPS: f64 = 1e-15;
const MIN_DSR_DENOM_SQ: f64 = 1e-12;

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

/// High-precision complementary error function `erfc(x)` for non-negative `x >= 0` using
/// all-positive power series (`x < 1.25`) and Legendre's continued fraction (`x >= 1.25`) via
/// modified Lentz iteration. Achieves `< 1e-14` relative accuracy without upper-tail cancellation.
#[must_use]
pub fn erfc_nonneg_precise(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x <= 0.0 {
        return 1.0;
    }
    if x >= 27.0 {
        return 0.0;
    }
    let x2 = x * x;
    if x < 1.25 {
        // erf(x) = (2 / sqrt(pi)) * exp(-x^2) * x * sum_{n>=0} (2*x^2)^n / (1*3*...*(2n+1))
        let mut term = 1.0_f64;
        let mut sum = 1.0_f64;
        for n in 1..=64_u32 {
            term *= (2.0 * x2) / f64::from(2 * n + 1);
            sum += term;
            if term <= sum * 1e-16 {
                break;
            }
        }
        let erf_x = std::f64::consts::FRAC_2_SQRT_PI * (-x2).exp() * x * sum;
        return (1.0 - erf_x).clamp(0.0, 1.0);
    }

    // Legendre continued fraction:
    // erfc(x) = (exp(-x^2) / sqrt(pi)) / g, where g = x + (1/2) / (x + (2/2) / (x + ...))
    const FPMIN: f64 = 1e-300;
    const EPS: f64 = 3e-15;
    let mut f = x.max(FPMIN);
    let mut c = f;
    let mut d = 0.0_f64;
    for n in 1..=200_u32 {
        let a_n = 0.5 * f64::from(n);
        d = x + a_n * d;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = x + a_n / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        let delta = c * d;
        f *= delta;
        if (delta - 1.0).abs() <= EPS {
            break;
        }
    }
    let scale = (-x2).exp() / std::f64::consts::PI.sqrt();
    (scale / f).clamp(0.0, 1.0)
}

/// High-precision standard normal upper-tail survival probability `P(Z >= z)` without catastrophic
/// `1 - Phi(z)` cancellation in extreme positive tails. Preserves `NaN`.
#[must_use]
pub fn norm_upper_tail(z: f64) -> f64 {
    if z.is_nan() {
        return f64::NAN;
    }
    if z.is_infinite() {
        return if z.is_sign_positive() { 0.0 } else { 1.0 };
    }
    let scaled = z.abs() / std::f64::consts::SQRT_2;
    let half_erfc = 0.5 * erfc_nonneg_precise(scaled);
    if z >= 0.0 {
        half_erfc.clamp(0.0, 1.0)
    } else {
        (1.0 - half_erfc).clamp(0.0, 1.0)
    }
}

/// Log-Gamma `ln(Gamma(z))` for `z > 0` via the 9-term Lanczos (`g = 7`) approximation
/// (`|err| < 2e-15` across `z >= 0.5`). Returns `None` for non-positive or non-finite input.
#[must_use]
pub fn ln_gamma(z: f64) -> Option<f64> {
    if !z.is_finite() || z <= 0.0 {
        return None;
    }
    const P: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    let zm1 = z - 1.0;
    let mut x = P[0];
    for (idx, &coeff) in P.iter().enumerate().skip(1) {
        x += coeff / (zm1 + idx as f64);
    }
    let t = zm1 + 7.5;
    let val = 0.5 * (2.0 * std::f64::consts::PI).ln() + (zm1 + 0.5) * t.ln() - t + x.ln();
    val.is_finite().then_some(val)
}

fn beta_continued_fraction(a: f64, b: f64, x: f64) -> Option<f64> {
    const MAX_ITERS: usize = 200;
    const EPS: f64 = 3e-15;
    const FPMIN: f64 = 1e-30;

    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;
    let mut c = 1.0_f64;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < FPMIN {
        d = FPMIN;
    }
    d = 1.0 / d;
    let mut h = d;

    for m in 1..=MAX_ITERS {
        let mf = m as f64;
        let m2 = 2.0 * mf;
        let aa_even = mf * (b - mf) * x / ((qam + m2) * (a + m2));
        d = 1.0 + aa_even * d;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = 1.0 + aa_even / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        h *= d * c;

        let aa_odd = -(a + mf) * (qab + mf) * x / ((a + m2) * (qap + m2));
        d = 1.0 + aa_odd * d;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = 1.0 + aa_odd / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        let delta = d * c;
        h *= delta;
        if !h.is_finite() {
            return None;
        }
        if (delta - 1.0).abs() <= EPS {
            return Some(h);
        }
    }
    None
}

/// Regularized incomplete beta function `I_x(a, b)` for `a > 0, b > 0, x in [0, 1]`.
/// Returns `None` on invalid inputs or non-convergence (fail-closed).
#[must_use]
pub fn reg_inc_beta(a: f64, b: f64, x: f64) -> Option<f64> {
    if !a.is_finite() || !b.is_finite() || !x.is_finite() || a <= 0.0 || b <= 0.0 {
        return None;
    }
    if !(0.0..=1.0).contains(&x) {
        return None;
    }
    if x == 0.0 {
        return Some(0.0);
    }
    if x == 1.0 {
        return Some(1.0);
    }
    let ln_bt = ln_gamma(a + b)? - ln_gamma(a)? - ln_gamma(b)? + a * x.ln() + b * (1.0 - x).ln();
    let bt = ln_bt.exp();
    if !bt.is_finite() {
        return None;
    }
    let val = if x < (a + 1.0) / (a + b + 2.0) {
        bt * beta_continued_fraction(a, b, x)? / a
    } else {
        1.0 - bt * beta_continued_fraction(b, a, 1.0 - x)? / b
    };
    val.is_finite().then(|| val.clamp(0.0, 1.0))
}

/// Exact one-sided Student-t upper-tail probability `P(T_df >= t)` for integer `df >= 1`.
/// Returns `None` for non-finite `t` or `df == 0`.
#[must_use]
pub fn student_t_upper_tail(t: f64, df: usize) -> Option<f64> {
    if !t.is_finite() || df == 0 {
        return None;
    }
    if t == 0.0 {
        return Some(0.5);
    }
    let dff = df as f64;
    let t2 = t * t;
    if !t2.is_finite() {
        return Some(if t > 0.0 { 0.0 } else { 1.0 });
    }
    let x = dff / (dff + t2);
    let two_sided = reg_inc_beta(0.5 * dff, 0.5, x)?;
    let p = if t > 0.0 {
        0.5 * two_sided
    } else {
        1.0 - 0.5 * two_sided
    };
    p.is_finite().then(|| p.clamp(0.0, 1.0))
}

/// Harmonic number `H(m) = sum_{i=1..m} 1/i` used by Benjamini-Yekutieli FDR under arbitrary
/// cross-hypothesis dependence (`m >= 1`). Exact summation for `m <= 10_000` and Euler-Maclaurin
/// expansion (`|rel_err| < 1e-15`) for larger `m`.
#[must_use]
pub fn harmonic_number(m: u64) -> f64 {
    if m <= 1 {
        return 1.0;
    }
    if m <= 10_000 {
        let mut sum = 0.0_f64;
        for i in (1..=m).rev() {
            sum += 1.0 / (i as f64);
        }
        return sum;
    }
    let mf = m as f64;
    let inv = 1.0 / mf;
    let inv2 = inv * inv;
    mf.ln() + std::f64::consts::EULER_GAMMA + 0.5 * inv - (inv2 / 12.0) + (inv2 * inv2 / 120.0)
}

/// Non-normal sample Sharpe, skewness, and kurtosis of a per-window equity series.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct WindowSeriesStats {
    pub(super) observed_sharpe: f64,
    pub(super) skewness: f64,
    pub(super) kurtosis: f64,
}

/// Compute unbiased sample Sharpe, population skewness, and population kurtosis over `K >= 2`
/// finite window equity deltas. Returns `None` on `< 2` windows, non-finite inputs, or degenerate
/// near-zero variance.
pub(super) fn compute_window_series_stats(values: &[f64]) -> Option<WindowSeriesStats> {
    let k = values.len();
    if k < 2 || !values.iter().all(|v| v.is_finite()) {
        return None;
    }
    let kf = k as f64;
    let mean = values.iter().sum::<f64>() / kf;
    let mut m2 = 0.0_f64;
    let mut m3 = 0.0_f64;
    let mut m4 = 0.0_f64;
    for &x in values {
        let d = x - mean;
        let d2 = d * d;
        m2 += d2;
        m3 += d2 * d;
        m4 += d2 * d2;
    }
    let sample_var = m2 / ((k - 1) as f64);
    if !sample_var.is_finite() || sample_var <= 0.0 {
        return None;
    }
    let sample_std = sample_var.sqrt();
    if !sample_std.is_finite() || sample_std <= MIN_STD_EPS {
        return None;
    }
    let pop_var = m2 / kf;
    let pop_std = pop_var.sqrt();
    if !pop_std.is_finite() || pop_std <= MIN_STD_EPS {
        return None;
    }
    let observed_sharpe = mean / sample_std;
    let skewness = (m3 / kf) / (pop_std * pop_std * pop_std);
    let kurtosis = (m4 / kf) / (pop_var * pop_var);
    if !observed_sharpe.is_finite() || !skewness.is_finite() || !kurtosis.is_finite() {
        return None;
    }
    Some(WindowSeriesStats {
        observed_sharpe,
        skewness,
        kurtosis,
    })
}

/// Mertens (2002) skew/kurtosis-adjusted Sharpe z-score against benchmark `sr0`.
pub(super) fn mertens_sharpe_z(stats: &WindowSeriesStats, k: usize, sr0: f64) -> Option<f64> {
    if k < 2 || !sr0.is_finite() {
        return None;
    }
    let sr = stats.observed_sharpe;
    let denom_sq = 1.0 - stats.skewness * sr + 0.25 * (stats.kurtosis - 1.0) * sr * sr;
    if !denom_sq.is_finite() || denom_sq <= MIN_DSR_DENOM_SQ {
        return None;
    }
    let z = (sr - sr0) * ((k - 1) as f64).sqrt() / denom_sq.sqrt();
    z.is_finite().then_some(z)
}

/// Deflated Sharpe Ratio probability `Phi(z_mertens(sr, sr0))`.
pub(super) fn deflated_sharpe_prob(stats: &WindowSeriesStats, k: usize, sr0: f64) -> Option<f64> {
    mertens_sharpe_z(stats, k, sr0).map(norm_cdf)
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
