//! Isolated Track 01 pure-quant alpha primitives: volatility normalization,
//! cross-sectional sector residualization, and monotonic toxicity classification.
//!
//! All components avoid cross-track state sharing, use finite-arithmetic guards,
//! and contain no `.unwrap()`/`.expect()` calls in production code paths.

use serde::{Deserialize, Serialize};

/// Configuration for EWMA volatility estimation and z-score normalization.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct VolNormalizerConfig {
    /// EWMA decay factor for squared returns in `(0.0, 1.0)`.
    pub ewma_lambda: f64,
    /// Minimum volatility floor preventing division by near-zero noise.
    pub vol_floor: f64,
    /// Symmetric clip applied to the output z-score.
    pub z_clip: f64,
    /// Minimum observations before returning non-zero signal.
    pub min_samples: usize,
}

impl Default for VolNormalizerConfig {
    fn default() -> Self {
        Self {
            ewma_lambda: 0.94,
            vol_floor: 1e-4,
            z_clip: 4.0,
            min_samples: 8,
        }
    }
}

/// Online EWMA volatility-normalized return signal for Track 01.
#[derive(Clone, Debug)]
pub struct VolNormalizedSignal {
    cfg: VolNormalizerConfig,
    ewma_var: f64,
    samples: usize,
}

impl VolNormalizedSignal {
    /// Construct a fresh normalizer, clamping config fields to safe bounds.
    #[must_use]
    pub fn new(cfg: VolNormalizerConfig) -> Self {
        let lambda = if cfg.ewma_lambda.is_finite() {
            cfg.ewma_lambda.clamp(0.05, 0.999)
        } else {
            0.94
        };
        let vol_floor = if cfg.vol_floor > 0.0 && (cfg.vol_floor * cfg.vol_floor).is_finite() {
            cfg.vol_floor
        } else {
            1e-4
        };
        let z_clip = if cfg.z_clip.is_finite() && cfg.z_clip > 0.0 {
            cfg.z_clip
        } else {
            4.0
        };
        Self {
            cfg: VolNormalizerConfig {
                ewma_lambda: lambda,
                vol_floor,
                z_clip,
                min_samples: cfg.min_samples.max(1),
            },
            ewma_var: vol_floor * vol_floor,
            samples: 0,
        }
    }

    /// Update state with an observed bar/event return and return clipped z-score.
    /// Returns with unrepresentable squared values leave EWMA variance unchanged.
    pub fn update(&mut self, ret: f64) -> f64 {
        let sq = ret * ret;
        if !sq.is_finite() {
            return 0.0;
        }
        if self.samples == 0 {
            self.ewma_var = sq.max(self.cfg.vol_floor * self.cfg.vol_floor);
        } else {
            let l = self.cfg.ewma_lambda;
            self.ewma_var =
                (l * self.ewma_var + (1.0 - l) * sq).max(self.cfg.vol_floor * self.cfg.vol_floor);
        }
        self.samples += 1;
        if self.samples < self.cfg.min_samples {
            return 0.0;
        }
        let vol = self.current_vol();
        if !vol.is_finite() || vol <= 0.0 {
            return 0.0;
        }
        (ret / vol).clamp(-self.cfg.z_clip, self.cfg.z_clip)
    }

    /// Return current annualized/per-step volatility estimate floored by `vol_floor`.
    #[must_use]
    pub fn current_vol(&self) -> f64 {
        self.ewma_var.sqrt().max(self.cfg.vol_floor)
    }

    /// Return the number of samples incorporated into the variance estimate.
    #[must_use]
    pub fn sample_count(&self) -> usize {
        self.samples
    }
}

/// Cross-sectional sector beta & sector-mean residualization configuration.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SectorResidualConfig {
    /// Clamp range for estimated asset beta against sector return.
    pub min_beta: f64,
    pub max_beta: f64,
    /// Minimum cross-sectional variance required before fitting linear beta.
    pub min_sector_var: f64,
}

impl Default for SectorResidualConfig {
    fn default() -> Self {
        Self {
            min_beta: 0.0,
            max_beta: 2.0,
            min_sector_var: 1e-8,
        }
    }
}

/// Cross-sectional observation for one instrument within a sector basket.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SectorPeerSample {
    /// Raw instrument return or signal.
    pub asset_value: f64,
    /// Matched common sector/factor benchmark value.
    pub sector_value: f64,
    /// Estimated beta of this asset relative to sector.
    pub beta: f64,
}

/// Strips common sector mean / beta exposure from per-symbol alpha scores.
#[derive(Clone, Debug)]
pub struct SectorResidualFilter {
    cfg: SectorResidualConfig,
}

impl Default for SectorResidualFilter {
    fn default() -> Self {
        Self::new(SectorResidualConfig::default())
    }
}

impl SectorResidualFilter {
    /// Construct a residualizer with bounded beta limits.
    #[must_use]
    pub fn new(cfg: SectorResidualConfig) -> Self {
        let min_beta = if cfg.min_beta.is_finite() {
            cfg.min_beta
        } else {
            0.0
        };
        let max_beta = if cfg.max_beta.is_finite() {
            cfg.max_beta.max(min_beta)
        } else {
            2.0_f64.max(min_beta)
        };
        let min_sector_var = if cfg.min_sector_var.is_finite() && cfg.min_sector_var > 0.0 {
            cfg.min_sector_var
        } else {
            1e-8
        };
        Self {
            cfg: SectorResidualConfig {
                min_beta,
                max_beta,
                min_sector_var,
            },
        }
    }

    /// Estimate linear OLS beta clamped to `[min_beta, max_beta]`.
    #[must_use]
    pub fn estimate_beta(&self, asset_series: &[f64], sector_series: &[f64]) -> f64 {
        let n = asset_series.len().min(sector_series.len());
        let pairs: Vec<(f64, f64)> = (0..n)
            .filter_map(|i| {
                let a = asset_series[i];
                let s = sector_series[i];
                (a.is_finite() && s.is_finite()).then_some((a, s))
            })
            .collect();
        if pairs.len() < 3 {
            return 1.0_f64.clamp(self.cfg.min_beta, self.cfg.max_beta);
        }
        let inv_n = 1.0 / pairs.len() as f64;
        let mean_a = pairs.iter().map(|(a, _)| *a).sum::<f64>() * inv_n;
        let mean_s = pairs.iter().map(|(_, s)| *s).sum::<f64>() * inv_n;
        let mut cov = 0.0;
        let mut var_s = 0.0;
        for (a, s) in pairs {
            let ds = s - mean_s;
            cov += (a - mean_a) * ds;
            var_s += ds * ds;
        }
        let denom = var_s * inv_n;
        if denom < self.cfg.min_sector_var || !cov.is_finite() {
            return 1.0_f64.clamp(self.cfg.min_beta, self.cfg.max_beta);
        }
        ((cov * inv_n) / denom).clamp(self.cfg.min_beta, self.cfg.max_beta)
    }

    /// Compute beta-neutral residuals and then cross-sectionally demean across finite peers.
    #[must_use]
    pub fn residualize_basket(&self, peers: &[SectorPeerSample]) -> Vec<f64> {
        let mut raw_res = Vec::with_capacity(peers.len());
        let mut sum = 0.0;
        let mut count = 0usize;
        for p in peers {
            if !p.asset_value.is_finite() || !p.sector_value.is_finite() || !p.beta.is_finite() {
                raw_res.push(None);
                continue;
            }
            let beta = p.beta.clamp(self.cfg.min_beta, self.cfg.max_beta);
            let res = p.asset_value - beta * p.sector_value;
            if res.is_finite() {
                sum += res;
                count += 1;
                raw_res.push(Some(res));
            } else {
                raw_res.push(None);
            }
        }
        let sector_mean = if count > 0 { sum / count as f64 } else { 0.0 };
        raw_res
            .into_iter()
            .map(|opt| opt.map_or(0.0, |v| v - sector_mean))
            .collect()
    }
}

/// Inputs to the monotonic microstructure toxicity classifier.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToxicityFeatures {
    /// Ratio of current spread to trailing baseline spread (`>= 0.0`; `1.0` = baseline).
    pub spread_expansion_ratio: f64,
    /// Unsigned L1/L2 book imbalance flip magnitude in `[0.0, 2.0]`.
    pub imbalance_flip_magnitude: f64,
    /// Unsigned normalized trade-flow imbalance (VPIN / signed flow proxy) in `[0.0, 1.0]`.
    pub flow_toxicity: f64,
}

/// Non-negative monotonic weights and blocking cutoff for toxicity gating.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonotonicToxicityConfig {
    pub w_spread: f64,
    pub w_imbalance: f64,
    pub w_flow: f64,
    /// Normalization scale controlling steepness in `(0.0, inf)`.
    pub temperature: f64,
    /// Gate blocks Track 01 entries when score `>= block_threshold`.
    pub block_threshold: f64,
}

impl Default for MonotonicToxicityConfig {
    fn default() -> Self {
        Self {
            w_spread: 0.40,
            w_imbalance: 0.30,
            w_flow: 0.50,
            temperature: 1.0,
            block_threshold: 0.65,
        }
    }
}

/// Monotonic bounded classifier (`score in [0.0, 1.0]`) guaranteeing non-decreasing
/// response whenever spread expansion, imbalance flip, or flow toxicity worsens.
#[derive(Clone, Copy, Debug)]
pub struct MonotonicToxicityClassifier {
    cfg: MonotonicToxicityConfig,
}

impl Default for MonotonicToxicityClassifier {
    fn default() -> Self {
        Self::new(MonotonicToxicityConfig::default())
    }
}

impl MonotonicToxicityClassifier {
    /// Build a classifier clamping weights non-negative so monotonicity holds by construction.
    #[must_use]
    pub fn new(cfg: MonotonicToxicityConfig) -> Self {
        let non_neg = |v: f64, fallback: f64| -> f64 {
            if v.is_finite() && v >= 0.0 {
                v
            } else {
                fallback
            }
        };
        let temp = if cfg.temperature.is_finite() && cfg.temperature > 1e-6 {
            cfg.temperature
        } else {
            1.0
        };
        let threshold = if cfg.block_threshold.is_finite() {
            cfg.block_threshold.clamp(0.0, 1.0)
        } else {
            0.65
        };
        Self {
            cfg: MonotonicToxicityConfig {
                w_spread: non_neg(cfg.w_spread, 0.40),
                w_imbalance: non_neg(cfg.w_imbalance, 0.30),
                w_flow: non_neg(cfg.w_flow, 0.50),
                temperature: temp,
                block_threshold: threshold,
            },
        }
    }

    /// Evaluate monotonic toxicity probability proxy in `[0.0, 1.0]`.
    /// Non-finite inputs or arithmetic overflow produce maximum toxicity.
    #[must_use]
    pub fn score(&self, f: ToxicityFeatures) -> f64 {
        if !f.spread_expansion_ratio.is_finite()
            || !f.imbalance_flip_magnitude.is_finite()
            || !f.flow_toxicity.is_finite()
        {
            return 1.0;
        }
        let spread_excess = (f.spread_expansion_ratio - 1.0).max(0.0);
        let imb_flip = f.imbalance_flip_magnitude.max(0.0);
        let flow = f.flow_toxicity.clamp(0.0, 1.0);
        let weighted = self.cfg.w_spread * spread_excess
            + self.cfg.w_imbalance * imb_flip
            + self.cfg.w_flow * flow;
        let z = weighted / self.cfg.temperature;
        if !z.is_finite() {
            return 1.0;
        }
        // Smooth strictly non-decreasing saturating map onto [0.0, 1.0].
        (z / (1.0 + z)).clamp(0.0, 1.0)
    }

    /// Return `true` when toxicity reaches or exceeds the configured entry block threshold.
    #[must_use]
    pub fn should_block(&self, f: ToxicityFeatures) -> bool {
        self.score(f) >= self.cfg.block_threshold
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vol_normalizer_warm_up_zero_vol_and_non_finite_safety() {
        let mut sig = VolNormalizedSignal::new(VolNormalizerConfig {
            min_samples: 3,
            vol_floor: 0.001,
            z_clip: 3.5,
            ..Default::default()
        });
        assert_eq!(sig.update(0.0), 0.0);
        assert_eq!(sig.update(0.0), 0.0);
        // Sample 3 finishes warmup; zero return stays 0.0 with finite positive vol floor.
        assert_eq!(sig.update(0.0), 0.0);
        assert!(sig.current_vol() >= 0.001);

        // Non-finite input returns 0.0 and does not poison state.
        assert_eq!(sig.update(f64::NAN), 0.0);
        assert_eq!(sig.update(f64::INFINITY), 0.0);
        assert_eq!(sig.sample_count(), 3);

        // Large return is clipped cleanly to z_clip.
        let z = sig.update(0.05);
        assert!(z.is_finite());
        assert!(z > 0.0 && z <= 3.5);
    }

    #[test]
    fn vol_normalizer_rejects_unrepresentable_squared_returns() {
        let mut signal = VolNormalizedSignal::new(VolNormalizerConfig {
            min_samples: 1,
            ..Default::default()
        });
        assert!(signal.update(0.01) > 0.0);
        let previous_vol = signal.current_vol();
        assert_eq!(signal.update(f64::MAX), 0.0);
        assert_eq!(signal.sample_count(), 1);
        assert_eq!(signal.current_vol(), previous_vol);
        assert!(signal.update(0.01) > 0.0);
    }

    #[test]
    fn vol_normalizer_rejects_an_unrepresentable_squared_floor() {
        let signal = VolNormalizedSignal::new(VolNormalizerConfig {
            vol_floor: f64::MAX,
            ..Default::default()
        });
        assert_eq!(
            signal.current_vol(),
            VolNormalizerConfig::default().vol_floor
        );
    }

    #[test]
    fn sector_residual_filter_strips_beta_and_sector_mean() {
        let filter = SectorResidualFilter::default();
        let sector = [0.01, -0.02, 0.015, -0.005, 0.02];
        let asset: Vec<f64> = sector.iter().map(|s| 1.5 * s).collect();
        let beta = filter.estimate_beta(&asset, &sector);
        assert!((beta - 1.5).abs() < 1e-6);

        let basket = [
            SectorPeerSample {
                asset_value: 0.03,
                sector_value: 0.01,
                beta: 1.5,
            },
            SectorPeerSample {
                asset_value: 0.01,
                sector_value: 0.01,
                beta: 1.5,
            },
            SectorPeerSample {
                asset_value: 0.02,
                sector_value: 0.01,
                beta: 1.5,
            },
        ];
        let res = filter.residualize_basket(&basket);
        let mean: f64 = res.iter().sum::<f64>() / res.len() as f64;
        assert!(mean.abs() < 1e-12);
        assert!(res[0] > res[2] && res[2] > res[1]);
    }

    #[test]
    fn monotonic_toxicity_is_non_decreasing_and_bounded() {
        let clf = MonotonicToxicityClassifier::default();
        let calm = ToxicityFeatures {
            spread_expansion_ratio: 1.0,
            imbalance_flip_magnitude: 0.0,
            flow_toxicity: 0.0,
        };
        assert_eq!(clf.score(calm), 0.0);
        assert!(!clf.should_block(calm));

        let mid = ToxicityFeatures {
            spread_expansion_ratio: 1.8,
            imbalance_flip_magnitude: 0.6,
            flow_toxicity: 0.4,
        };
        let stressed = ToxicityFeatures {
            spread_expansion_ratio: 3.5,
            imbalance_flip_magnitude: 1.2,
            flow_toxicity: 0.85,
        };
        let extreme = ToxicityFeatures {
            spread_expansion_ratio: 8.0,
            imbalance_flip_magnitude: 2.0,
            flow_toxicity: 1.0,
        };
        let s_mid = clf.score(mid);
        let s_str = clf.score(stressed);
        let s_ext = clf.score(extreme);
        assert!((0.0..=1.0).contains(&s_mid));
        assert!(s_mid <= s_str && s_str <= s_ext && s_ext <= 1.0);
        assert!(clf.should_block(extreme));

        // Single-axis monotonicity across all three inputs.
        assert!(
            clf.score(ToxicityFeatures {
                spread_expansion_ratio: mid.spread_expansion_ratio + 0.5,
                ..mid
            }) >= s_mid
        );
        assert!(
            clf.score(ToxicityFeatures {
                imbalance_flip_magnitude: mid.imbalance_flip_magnitude + 0.5,
                ..mid
            }) >= s_mid
        );
        assert!(
            clf.score(ToxicityFeatures {
                flow_toxicity: mid.flow_toxicity + 0.3,
                ..mid
            }) >= s_mid
        );
    }

    #[test]
    fn monotonic_toxicity_blocks_each_non_finite_feature() {
        let clf = MonotonicToxicityClassifier::default();
        let calm = ToxicityFeatures {
            spread_expansion_ratio: 1.0,
            imbalance_flip_magnitude: 0.0,
            flow_toxicity: 0.0,
        };
        for features in [
            ToxicityFeatures {
                spread_expansion_ratio: f64::INFINITY,
                ..calm
            },
            ToxicityFeatures {
                imbalance_flip_magnitude: f64::NAN,
                ..calm
            },
            ToxicityFeatures {
                flow_toxicity: f64::NEG_INFINITY,
                ..calm
            },
        ] {
            assert_eq!(clf.score(features), 1.0);
            assert!(clf.should_block(features));
        }
    }

    #[test]
    fn monotonic_toxicity_saturates_when_weighted_score_overflows() {
        let clf = MonotonicToxicityClassifier::new(MonotonicToxicityConfig {
            w_spread: f64::MAX,
            ..Default::default()
        });
        let features = ToxicityFeatures {
            spread_expansion_ratio: 4.0,
            imbalance_flip_magnitude: 0.0,
            flow_toxicity: 0.0,
        };
        assert_eq!(clf.score(features), 1.0);
        assert!(clf.should_block(features));
    }
}
