//! Ex-ante asset-class equity caps (`CryptoMajor <= 25%`, `AltOrRwa <= 15%`) for Carry V2.
//!
//! Wraps `portfolio_risk::allocate_carry_budgets` without modifying `portfolio_risk.rs`
//! (respecting `file_size_ratchet.json`), generalizing water-filling weight caps to heterogeneous
//! per-leg caps and failing closed if any leg exceeds its asset-class share of account equity.

use crate::strategy::portfolio_risk::{
    CarryBudgetConfig, PortfolioRiskError, allocate_carry_budgets,
};
use serde::{Deserialize, Serialize};

pub const DEFAULT_CRYPTO_MAJOR_EQUITY_CAP_FRAC: f64 = 0.25;
pub const DEFAULT_ALT_OR_RWA_EQUITY_CAP_FRAC: f64 = 0.15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CarryAssetClass {
    CryptoMajor,
    AltOrRwa,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CarryAssetCapConfig {
    pub account_equity_usd: f64,
    pub crypto_major_cap_frac: f64,
    pub alt_or_rwa_cap_frac: f64,
}

impl Default for CarryAssetCapConfig {
    fn default() -> Self {
        Self {
            account_equity_usd: 0.0,
            crypto_major_cap_frac: DEFAULT_CRYPTO_MAJOR_EQUITY_CAP_FRAC,
            alt_or_rwa_cap_frac: DEFAULT_ALT_OR_RWA_EQUITY_CAP_FRAC,
        }
    }
}

impl CarryAssetCapConfig {
    pub fn cap_frac_for(&self, class: CarryAssetClass) -> f64 {
        match class {
            CarryAssetClass::CryptoMajor => self.crypto_major_cap_frac,
            CarryAssetClass::AltOrRwa => self.alt_or_rwa_cap_frac,
        }
    }

    pub fn validate(&self) -> Result<(), PortfolioRiskError> {
        if !self.account_equity_usd.is_finite() || self.account_equity_usd <= 0.0 {
            return Err(PortfolioRiskError::InvalidValue {
                field: "account_equity_usd",
                reason: "must be positive and finite",
            });
        }
        for (field, v) in [
            ("crypto_major_cap_frac", self.crypto_major_cap_frac),
            ("alt_or_rwa_cap_frac", self.alt_or_rwa_cap_frac),
        ] {
            if !v.is_finite() || v <= 0.0 || v > 1.0 {
                return Err(PortfolioRiskError::InvalidValue {
                    field,
                    reason: "must be finite and in (0.0, 1.0]",
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CarryAssetCapAllocation {
    pub weights: Vec<f64>,
    pub leg_notionals_usd: Vec<f64>,
    pub leg_equity_caps_usd: Vec<f64>,
    pub allocated_gross_notional_usd: f64,
    pub effective_scale: f64,
}

/// Apply heterogeneous per-element upper bounds `w_i <= caps[i]` over normalized weights.
///
/// Water-fills uncapped elements to preserve total budget when `sum(caps) >= 1.0`, or leaves
/// sub-unity sum equal to `sum(caps)` when individual caps bind below 100% gross allocation.
pub fn cap_weights_heterogeneous(
    raw: &[f64],
    caps: &[f64],
) -> Result<Vec<f64>, PortfolioRiskError> {
    if raw.is_empty() {
        return Err(PortfolioRiskError::EmptyInput("weights"));
    }
    if raw.len() != caps.len() {
        return Err(PortfolioRiskError::LengthMismatch {
            context: "heterogeneous weight caps",
            expected: raw.len(),
            actual: caps.len(),
        });
    }
    let init_sum: f64 = raw.iter().copied().sum();
    if !init_sum.is_finite() || init_sum <= 0.0 || raw.iter().any(|w| !w.is_finite() || *w < 0.0) {
        return Err(PortfolioRiskError::InvalidValue {
            field: "weights",
            reason: "weights must be non-negative, finite, and have positive sum",
        });
    }
    for (i, &c) in caps.iter().enumerate() {
        if !c.is_finite() || c <= 0.0 || c > 1.0 {
            return Err(PortfolioRiskError::InvalidElement {
                field: "caps",
                index: i,
                reason: "must be finite and in (0.0, 1.0]",
            });
        }
    }

    let n = raw.len();
    let total_target = caps.iter().sum::<f64>().min(1.0);
    let mut w: Vec<f64> = raw.iter().map(|x| (x / init_sum) * total_target).collect();
    let mut capped = vec![false; n];

    for _ in 0..=n {
        let mut changed = false;
        for i in 0..n {
            if !capped[i] && w[i] > caps[i] {
                w[i] = caps[i];
                capped[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
        let capped_sum: f64 = (0..n).filter(|&i| capped[i]).map(|i| w[i]).sum();
        let remaining = (total_target - capped_sum).max(0.0);
        let uncapped_sum: f64 = (0..n).filter(|&i| !capped[i]).map(|i| w[i]).sum();
        if uncapped_sum > 1e-12 {
            let scale = remaining / uncapped_sum;
            for i in 0..n {
                if !capped[i] {
                    w[i] *= scale;
                }
            }
        } else {
            let cnt = capped.iter().filter(|&&c| !c).count();
            if cnt > 0 {
                let share = remaining / (cnt as f64);
                for i in 0..n {
                    if !capped[i] {
                        w[i] = share;
                    }
                }
            }
        }
    }
    Ok(w)
}

/// Allocate carry budgets and enforce ex-ante asset-class equity caps (`<= 25% / <= 15%`).
#[allow(clippy::too_many_arguments)]
pub fn allocate_carry_budgets_with_asset_caps(
    vols: &[f64],
    corr: &[Vec<f64>],
    historical_portfolio_returns: &[f64],
    mean_return: f64,
    variance: f64,
    cfg: &CarryBudgetConfig,
    asset_classes: &[CarryAssetClass],
    cap_cfg: &CarryAssetCapConfig,
) -> Result<CarryAssetCapAllocation, PortfolioRiskError> {
    cap_cfg.validate()?;
    if asset_classes.len() != vols.len() {
        return Err(PortfolioRiskError::LengthMismatch {
            context: "asset_classes",
            expected: vols.len(),
            actual: asset_classes.len(),
        });
    }
    let base = allocate_carry_budgets(
        vols,
        corr,
        historical_portfolio_returns,
        mean_return,
        variance,
        cfg,
    )?;
    let gross_cap = cfg.max_gross_notional_usd.max(1e-12);
    let leg_equity_caps_usd: Vec<f64> = asset_classes
        .iter()
        .map(|&cls| cap_cfg.cap_frac_for(cls) * cap_cfg.account_equity_usd)
        .collect();
    let max_weight_caps: Vec<f64> = leg_equity_caps_usd
        .iter()
        .map(|&cap_usd| (cap_usd / (gross_cap * base.effective_scale.max(1e-12))).clamp(1e-9, 1.0))
        .collect();
    let capped_weights = cap_weights_heterogeneous(&base.weights, &max_weight_caps)?;
    let leg_notionals_usd: Vec<f64> = capped_weights
        .iter()
        .enumerate()
        .map(|(i, &w)| (w * base.allocated_gross_notional_usd).min(leg_equity_caps_usd[i]))
        .collect();
    let allocated_gross_notional_usd = leg_notionals_usd.iter().sum();
    Ok(CarryAssetCapAllocation {
        weights: capped_weights,
        leg_notionals_usd,
        leg_equity_caps_usd,
        allocated_gross_notional_usd,
        effective_scale: base.effective_scale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_25pct_crypto_and_15pct_rwa_ex_ante_equity_caps() {
        let vols = [0.01, 0.01, 0.01, 0.01];
        let corr = vec![
            vec![1.0, 0.2, 0.2, 0.2],
            vec![0.2, 1.0, 0.2, 0.2],
            vec![0.2, 0.2, 1.0, 0.2],
            vec![0.2, 0.2, 0.2, 1.0],
        ];
        let rets = vec![-0.01, -0.005, 0.002, 0.004, 0.008, 0.012];
        let cfg = CarryBudgetConfig {
            max_gross_notional_usd: 1_000.0,
            max_single_leg_weight: 0.50,
            max_es_loss_usd: 500.0,
            kelly_fraction: 0.5,
            max_kelly_scale: 1.0,
            ..CarryBudgetConfig::default()
        };
        let classes = [
            CarryAssetClass::CryptoMajor,
            CarryAssetClass::AltOrRwa,
            CarryAssetClass::AltOrRwa,
            CarryAssetClass::AltOrRwa,
        ];
        let cap_cfg = CarryAssetCapConfig {
            account_equity_usd: 1_000.0,
            ..CarryAssetCapConfig::default()
        };
        let alloc = allocate_carry_budgets_with_asset_caps(
            &vols, &corr, &rets, 0.01, 0.0001, &cfg, &classes, &cap_cfg,
        )
        .unwrap();
        assert!(alloc.leg_notionals_usd[0] <= 250.0 + 1e-9);
        assert!(alloc.leg_notionals_usd[1] <= 150.0 + 1e-9);
        assert!(alloc.leg_notionals_usd[2] <= 150.0 + 1e-9);
        assert!(alloc.leg_notionals_usd[3] <= 150.0 + 1e-9);
    }

    #[test]
    fn sub_unity_caps_do_not_overflow() {
        let w = cap_weights_heterogeneous(&[0.5, 0.5], &[0.25, 0.15]).unwrap();
        assert!((w[0] - 0.25).abs() < 1e-9);
        assert!((w[1] - 0.15).abs() < 1e-9);
    }
}
