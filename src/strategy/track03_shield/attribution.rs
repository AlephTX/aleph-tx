//! B1 + B3 zero-hotpath attribution telemetry for Track 03 (`01_quant_profit` / `03_incentive_turnover`).

use serde::Serialize;
use std::cmp::Ordering;

/// Default single-symbol PnL share warning threshold (`<= 60%`) flagged by B1 audit.
pub const DEFAULT_SYMBOL_PNL_WARN_SHARE: f64 = 0.60;

/// End-of-session symbol concentration & per-`$1M` friction attribution (0 DoF).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Track03AttributionReport {
    pub dominant_symbol: Option<String>,
    pub dominant_symbol_pnl_share: Option<f64>,
    pub ex_dominant_symbol_net_pnl_usd: f64,
    pub symbol_pnl_concentration_warn: bool,
    pub fee_usd_per_m: f64,
    pub spread_capture_usd_per_m: f64,
    pub holding_drift_usd_per_m: f64,
    pub passive_exit_usd_per_m: f64,
    pub taker_exit_slippage_usd_per_m: f64,
    pub net_wear_usd_per_m: f64,
    pub obi_veto_blocks: u64,
    pub markout_cooldown_blocks: u64,
}

fn per_m(val_usd: f64, total_vol_usd: f64) -> f64 {
    if total_vol_usd.is_finite() && total_vol_usd > 1e-9 && val_usd.is_finite() {
        (val_usd / total_vol_usd) * 1_000_000.0
    } else {
        0.0
    }
}

/// Compute B1 single-symbol PnL concentration and B3 per-`$1M` turnover cost decomposition.
#[allow(clippy::too_many_arguments)]
pub fn compute_track03_attribution(
    arm_pnls: &[(&str, f64)],
    agg_realized_usd: f64,
    agg_unrealized_usd: f64,
    fees_usd: f64,
    spread_capture_usd: f64,
    holding_drift_usd: f64,
    passive_exit_pnl_usd: f64,
    taker_exit_slippage_usd: f64,
    total_vol_usd: f64,
    warn_cap_pct: f64,
    obi_veto_blocks: u64,
    markout_cooldown_blocks: u64,
) -> Track03AttributionReport {
    let agg_net_pnl = agg_realized_usd + agg_unrealized_usd;

    let mut best_pos: Option<(&str, f64)> = None;
    for &(sym, pnl) in arm_pnls {
        if !pnl.is_finite() || pnl <= 0.0 {
            continue;
        }
        let replace = match best_pos {
            None => true,
            Some((best_sym, best_pnl)) => match pnl.total_cmp(&best_pnl) {
                Ordering::Greater => true,
                Ordering::Equal => sym < best_sym,
                Ordering::Less => false,
            },
        };
        if replace {
            best_pos = Some((sym, pnl));
        }
    }

    let (dominant_symbol, dominant_symbol_pnl_share, ex_dominant_symbol_net_pnl_usd) =
        if arm_pnls.len() >= 2
            && agg_net_pnl.is_finite()
            && agg_net_pnl > 1e-9
            && let Some((sym, best_pnl)) = best_pos
        {
            // Intentionally NOT clamped to 1.0: share > 1.0 exposes other arms losing money.
            let share = best_pnl / agg_net_pnl;
            (Some(sym.to_owned()), Some(share), agg_net_pnl - best_pnl)
        } else {
            (None, None, agg_net_pnl)
        };

    let symbol_pnl_concentration_warn = warn_cap_pct.is_finite()
        && warn_cap_pct > 0.0
        && dominant_symbol_pnl_share.is_some_and(|s| s > warn_cap_pct);

    Track03AttributionReport {
        dominant_symbol,
        dominant_symbol_pnl_share,
        ex_dominant_symbol_net_pnl_usd,
        symbol_pnl_concentration_warn,
        fee_usd_per_m: per_m(fees_usd, total_vol_usd),
        spread_capture_usd_per_m: per_m(spread_capture_usd, total_vol_usd),
        holding_drift_usd_per_m: per_m(holding_drift_usd, total_vol_usd),
        passive_exit_usd_per_m: per_m(passive_exit_pnl_usd, total_vol_usd),
        taker_exit_slippage_usd_per_m: per_m(taker_exit_slippage_usd, total_vol_usd),
        net_wear_usd_per_m: per_m(-agg_net_pnl, total_vol_usd),
        obi_veto_blocks,
        markout_cooldown_blocks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclamped_concentration_share_and_warn_trigger() {
        let rep = compute_track03_attribution(
            &[("AMZN", -4.0), ("META", 10.0), ("MU", 0.0)],
            6.0,
            0.0,
            0.0,
            10.0,
            -2.0,
            -1.0,
            -1.0,
            1_000_000.0,
            DEFAULT_SYMBOL_PNL_WARN_SHARE,
            3,
            2,
        );
        assert_eq!(rep.dominant_symbol.as_deref(), Some("META"));
        let share = rep.dominant_symbol_pnl_share.unwrap();
        assert!((share - (10.0 / 6.0)).abs() < 1e-12, "share={share}");
        assert!(share > 1.0);
        assert!((rep.ex_dominant_symbol_net_pnl_usd - (-4.0)).abs() < 1e-12);
        assert!(rep.symbol_pnl_concentration_warn);
        assert_eq!(rep.obi_veto_blocks, 3);
        assert_eq!(rep.markout_cooldown_blocks, 2);
    }

    #[test]
    fn deterministic_tie_break_and_division_safety() {
        let rep_tie = compute_track03_attribution(
            &[("MSFT", 5.0), ("AAPL", 5.0)],
            10.0,
            0.0,
            0.0,
            10.0,
            0.0,
            0.0,
            0.0,
            500_000.0,
            DEFAULT_SYMBOL_PNL_WARN_SHARE,
            0,
            0,
        );
        assert_eq!(rep_tie.dominant_symbol.as_deref(), Some("AAPL"));
        assert!((rep_tie.dominant_symbol_pnl_share.unwrap() - 0.5).abs() < 1e-12);
        assert!(!rep_tie.symbol_pnl_concentration_warn);

        let rep_zero = compute_track03_attribution(
            &[("AAPL", 0.0), ("META", -2.0)],
            -2.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            DEFAULT_SYMBOL_PNL_WARN_SHARE,
            0,
            0,
        );
        assert_eq!(rep_zero.dominant_symbol, None);
        assert_eq!(rep_zero.dominant_symbol_pnl_share, None);
        assert!(!rep_zero.symbol_pnl_concentration_warn);
        assert_eq!(rep_zero.net_wear_usd_per_m, 0.0);
    }

    #[test]
    fn wear_additive_identity_holds() {
        let spread = 12.5;
        let drift = -30.0;
        let p_exit = 4.5;
        let t_slip = -7.0;
        let fees = 15.0;
        let realized = spread + drift + p_exit + t_slip - fees;
        let rep = compute_track03_attribution(
            &[("NVDA", realized)],
            realized,
            0.0,
            fees,
            spread,
            drift,
            p_exit,
            t_slip,
            2_000_000.0,
            DEFAULT_SYMBOL_PNL_WARN_SHARE,
            1,
            4,
        );
        let reconstructed = rep.fee_usd_per_m
            - (rep.spread_capture_usd_per_m
                + rep.holding_drift_usd_per_m
                + rep.passive_exit_usd_per_m
                + rep.taker_exit_slippage_usd_per_m);
        assert!((reconstructed - rep.net_wear_usd_per_m).abs() < 1e-9);
    }
}
