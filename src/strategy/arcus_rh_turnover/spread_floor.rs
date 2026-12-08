//! Quote-pricing & spread-floor module for [`super::ArcusRhTurnoverEngine`].
//!
//! Decouples `basis_ewma_bps` when `carry_rotation.enabled == false` so immediate-hedge
//! quotes price directly off executable Lighter-RH BBO (`rh_book.bid_px / ask_px`)
//! plus fees and `spread_floor_bps`, validates RH BBO integrity & L1 depth, and
//! provides an optional early basis-convergence exit check for `CarryRotation`.

use super::{ArcusRhTurnoverConfig, OrderSide, VenueBook, round_price_to_tick};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImmediateHedgePricingConfig {
    /// Enables immediate-hedge pricing controls when `carry_rotation.enabled == false`.
    pub enabled: bool,
    /// Required cross-venue edge (bps) above RH BBO + fees/fx_drag.
    /// Positive enforces a profit cushion; bounded negative (e.g. `-0.15`) permits bounded
    /// turnover wear offset by Arcus T5 `-0.20bp` rebates.
    pub spread_floor_bps: f64,
    /// When `true` and `carry_rotation.enabled == false`, ignores `basis_ewma_bps` on opening legs.
    pub decouple_basis_ewma: bool,
    /// When `true`, inventory-reducing legs keep `basis_ewma_bps` anchoring even when opening legs decouple.
    pub reducing_uses_basis_ewma: bool,
    /// Optional separate spread floor (bps) applied only to inventory-reducing legs when `immediate_hedge_pricing.enabled == true`.
    pub reduce_spread_floor_bps: Option<f64>,
    /// Requires opposing RH L1 notional `>= clip_usd * min_rh_l1_depth_fraction` before opening (`0.0` disables).
    pub min_rh_l1_depth_fraction: f64,
    /// When `> 0.0` and `carry_rotation.enabled == true`, permits reducing-side close prior to
    /// `min_hold_ms` once projected round-trip net spread reaches `carry_profit_exit_bps`.
    pub carry_profit_exit_bps: f64,
}

impl Default for ImmediateHedgePricingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            spread_floor_bps: 0.5,
            decouple_basis_ewma: true,
            reducing_uses_basis_ewma: false,
            reduce_spread_floor_bps: None,
            min_rh_l1_depth_fraction: 0.0,
            carry_profit_exit_bps: 0.0,
        }
    }
}

impl ImmediateHedgePricingConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.spread_floor_bps.is_finite() && (-5.0..=100.0).contains(&self.spread_floor_bps),
            "immediate_hedge_pricing.spread_floor_bps must be finite and in [-5.0, 100.0]"
        );
        if let Some(rf) = self.reduce_spread_floor_bps {
            ensure!(
                rf.is_finite() && (-5.0..=100.0).contains(&rf),
                "immediate_hedge_pricing.reduce_spread_floor_bps must be finite and in [-5.0, 100.0]"
            );
        }
        ensure!(
            self.min_rh_l1_depth_fraction.is_finite()
                && (0.0..=10.0).contains(&self.min_rh_l1_depth_fraction),
            "immediate_hedge_pricing.min_rh_l1_depth_fraction must be finite and in [0.0, 10.0]"
        );
        ensure!(
            self.carry_profit_exit_bps.is_finite() && self.carry_profit_exit_bps >= 0.0,
            "immediate_hedge_pricing.carry_profit_exit_bps must be finite and >= 0"
        );
        Ok(())
    }
}

pub struct QuoteCalcInput {
    pub arc_book: VenueBook,
    pub rh_book: VenueBook,
    pub rh_micro: f64,
    pub rh_slow_ewma_px: f64,
    pub basis_ewma_bps: f64,
    pub arc_confirmed_pos: f64,
    pub max_inventory_usd: f64,
    pub inventory_skew_bps: f64,
    pub lead_beta: f64,
    pub max_lead_shift_bps: f64,
    pub arcus_maker_fee_bps: f64,
    pub rh_taker_fee_bps: f64,
    pub fx_drag_bps: f64,
    pub entry_edge_bps: f64,
    pub clip_usd: f64,
    pub max_improve_ticks: u32,
    pub tick_size: f64,
    pub carry_enabled: bool,
    pub immediate: ImmediateHedgePricingConfig,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TargetQuotes {
    pub target_bid_px: f64,
    pub target_ask_px: f64,
    pub bid_open_allowed: bool,
    pub ask_open_allowed: bool,
}

pub fn compute_target_quotes_for_cfg(
    cfg: &ArcusRhTurnoverConfig,
    arc_book: VenueBook,
    rh_book: VenueBook,
    rh_micro: f64,
    rh_slow_ewma_px: f64,
    basis_ewma_bps: f64,
    arc_confirmed_pos: f64,
) -> Option<TargetQuotes> {
    compute_target_quotes(&QuoteCalcInput {
        arc_book,
        rh_book,
        rh_micro,
        rh_slow_ewma_px,
        basis_ewma_bps,
        arc_confirmed_pos,
        max_inventory_usd: cfg.max_inventory_usd,
        inventory_skew_bps: cfg.inventory_skew_bps,
        lead_beta: cfg.lead_beta,
        max_lead_shift_bps: cfg.max_lead_shift_bps,
        arcus_maker_fee_bps: cfg.arcus_maker_fee_bps,
        rh_taker_fee_bps: cfg.rh_taker_fee_bps,
        fx_drag_bps: cfg.fx_drag_bps,
        entry_edge_bps: cfg.entry_edge_bps,
        clip_usd: cfg.clip_usd,
        max_improve_ticks: cfg.max_improve_ticks,
        tick_size: cfg.tick_size,
        carry_enabled: cfg.carry_rotation.enabled,
        immediate: cfg.immediate_hedge_pricing,
    })
}

/// Compute strictly PostOnly bid/ask targets on Arcus relative to Lighter-RH.
/// Returns `None` (pull quotes) if either book is non-finite or crossed.
pub fn compute_target_quotes(inp: &QuoteCalcInput) -> Option<TargetQuotes> {
    if !inp.arc_book.is_valid() || !inp.rh_book.is_valid() {
        return None;
    }
    let arc_mid = inp.arc_book.mid();
    if !arc_mid.is_finite() || arc_mid <= 0.0 {
        return None;
    }
    let rh_impulse_bps = if inp.rh_slow_ewma_px > 0.0 && inp.rh_micro.is_finite() {
        ((inp.rh_micro / inp.rh_slow_ewma_px) - 1.0) * 10_000.0
    } else {
        0.0
    };
    let lead_shift_bps =
        (inp.lead_beta * rh_impulse_bps).clamp(-inp.max_lead_shift_bps, inp.max_lead_shift_bps);
    let inv_notional = inp.arc_confirmed_pos * arc_mid;
    let inv_ratio = (inv_notional / inp.max_inventory_usd).clamp(-1.0, 1.0);
    let skew_bps = inv_ratio * inp.inventory_skew_bps;

    let immediate_active = inp.immediate.enabled && !inp.carry_enabled;
    let bid_reduces = inp.arc_confirmed_pos < -1e-9;
    let ask_reduces = inp.arc_confirmed_pos > 1e-9;
    let bid_decoupled = immediate_active
        && inp.immediate.decouple_basis_ewma
        && !(bid_reduces && inp.immediate.reducing_uses_basis_ewma);
    let ask_decoupled = immediate_active
        && inp.immediate.decouple_basis_ewma
        && !(ask_reduces && inp.immediate.reducing_uses_basis_ewma);
    let bid_basis_bps = if bid_decoupled {
        0.0
    } else {
        inp.basis_ewma_bps
    };
    let ask_basis_bps = if ask_decoupled {
        0.0
    } else {
        inp.basis_ewma_bps
    };
    let open_edge_bps = if immediate_active {
        inp.immediate.spread_floor_bps
    } else {
        inp.entry_edge_bps
    };
    let reduce_edge_bps = if immediate_active {
        inp.immediate
            .reduce_spread_floor_bps
            .unwrap_or(open_edge_bps)
    } else {
        inp.entry_edge_bps
    };
    let base_fees_bps = inp.arcus_maker_fee_bps + inp.rh_taker_fee_bps + inp.fx_drag_bps;
    let bid_hurdle_bps = base_fees_bps
        + if bid_reduces {
            reduce_edge_bps
        } else {
            open_edge_bps
        };
    let ask_hurdle_bps = base_fees_bps
        + if ask_reduces {
            reduce_edge_bps
        } else {
            open_edge_bps
        };

    let bid_anchor_mult = 1.0 + (bid_basis_bps + lead_shift_bps - skew_bps) / 10_000.0;
    let ask_anchor_mult = 1.0 + (ask_basis_bps + lead_shift_bps - skew_bps) / 10_000.0;
    let raw_bid_floor = inp.rh_book.bid_px * (1.0 - bid_hurdle_bps / 10_000.0);
    let raw_ask_ceil = inp.rh_book.ask_px * (1.0 + ask_hurdle_bps / 10_000.0);
    let bid_anchored = inp.rh_book.bid_px * bid_anchor_mult * (1.0 - bid_hurdle_bps / 10_000.0);
    let ask_anchored = inp.rh_book.ask_px * ask_anchor_mult * (1.0 + ask_hurdle_bps / 10_000.0);
    let bid_clamp_floor =
        immediate_active && !(bid_reduces && inp.immediate.reducing_uses_basis_ewma);
    let ask_clamp_ceil =
        immediate_active && !(ask_reduces && inp.immediate.reducing_uses_basis_ewma);
    let raw_bid_px = if bid_clamp_floor {
        bid_anchored.min(raw_bid_floor)
    } else {
        bid_anchored
    };
    let raw_ask_px = if ask_clamp_ceil {
        ask_anchored.max(raw_ask_ceil)
    } else {
        ask_anchored
    };

    let improve_delta = f64::from(inp.max_improve_ticks) * inp.tick_size;
    let max_post_only_bid =
        (inp.arc_book.ask_px - inp.tick_size).min(inp.arc_book.bid_px + improve_delta);
    let min_post_only_ask =
        (inp.arc_book.bid_px + inp.tick_size).max(inp.arc_book.ask_px - improve_delta);

    let target_bid_px = round_price_to_tick(
        raw_bid_px.min(max_post_only_bid),
        inp.tick_size,
        OrderSide::Buy,
    );
    let target_ask_px = round_price_to_tick(
        raw_ask_px.max(min_post_only_ask),
        inp.tick_size,
        OrderSide::Sell,
    );

    let (bid_open_allowed, ask_open_allowed) =
        if immediate_active && inp.immediate.min_rh_l1_depth_fraction > 0.0 {
            let min_usd = inp.clip_usd * inp.immediate.min_rh_l1_depth_fraction;
            let rh_bid_usd = inp.rh_book.bid_px * inp.rh_book.bid_sz;
            let rh_ask_usd = inp.rh_book.ask_px * inp.rh_book.ask_sz;
            (rh_bid_usd >= min_usd, rh_ask_usd >= min_usd)
        } else {
            (true, true)
        };

    Some(TargetQuotes {
        target_bid_px,
        target_ask_px,
        bid_open_allowed,
        ask_open_allowed,
    })
}

/// Returns `true` when closing the active `CarryRotation` spread clears `carry_profit_exit_bps`.
#[allow(clippy::too_many_arguments)]
pub fn carry_early_profit_exit_ready(
    carry_profit_exit_bps: f64,
    arc_confirmed_pos: f64,
    net_unhedged_pos: f64,
    unrealized_pnl_usd: f64,
    rh_book: VenueBook,
    target_bid_px: f64,
    target_ask_px: f64,
    rt_fee_per_leg_bps: f64,
) -> bool {
    if carry_profit_exit_bps <= 0.0
        || arc_confirmed_pos.abs() <= 1e-9
        || net_unhedged_pos.abs() > 1e-6
        || !rh_book.is_valid()
    {
        return false;
    }
    let mid = rh_book.mid();
    if !mid.is_finite() || mid <= 0.0 || !unrealized_pnl_usd.is_finite() {
        return false;
    }
    let exit_spread_bps = if arc_confirmed_pos > 0.0 {
        if target_ask_px <= 0.0 {
            return false;
        }
        ((target_ask_px - rh_book.ask_px) / mid) * 10_000.0
    } else {
        if target_bid_px <= 0.0 {
            return false;
        }
        ((rh_book.bid_px - target_bid_px) / mid) * 10_000.0
    };
    let entry_locked_bps = (unrealized_pnl_usd / (arc_confirmed_pos.abs() * mid)) * 10_000.0;
    let net_rt_bps = entry_locked_bps + exit_spread_bps - 2.0 * rt_fee_per_leg_bps;
    net_rt_bps.is_finite() && net_rt_bps >= carry_profit_exit_bps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_book(bid: f64, ask: f64, bsz: f64, asz: f64) -> VenueBook {
        VenueBook {
            bid_px: bid,
            ask_px: ask,
            bid_sz: bsz,
            ask_sz: asz,
            source_ms: 1_000,
            receipt_ms: 1_000,
        }
    }

    fn base_inp(arc_book: VenueBook, rh_book: VenueBook) -> QuoteCalcInput {
        QuoteCalcInput {
            arc_book,
            rh_book,
            rh_micro: rh_book.mid(),
            rh_slow_ewma_px: rh_book.mid(),
            basis_ewma_bps: 8.0, // Positive Arcus premium would pull legacy bid above RH bid!
            arc_confirmed_pos: 0.0,
            max_inventory_usd: 400.0,
            inventory_skew_bps: 1.5,
            lead_beta: 0.0,
            max_lead_shift_bps: 5.0,
            arcus_maker_fee_bps: 0.0,
            rh_taker_fee_bps: 0.0,
            fx_drag_bps: 0.0,
            entry_edge_bps: 0.0,
            clip_usd: 200.0,
            max_improve_ticks: 2,
            tick_size: 0.01,
            carry_enabled: false,
            immediate: ImmediateHedgePricingConfig::default(),
        }
    }

    #[test]
    fn decoupled_immediate_mode_blocks_negative_spread_open_under_positive_basis() {
        let arc = mk_book(100.06, 100.12, 5.0, 5.0);
        let rh = mk_book(100.00, 100.02, 5.0, 5.0);

        let mut legacy = base_inp(arc, rh);
        let q_leg = compute_target_quotes(&legacy).expect("valid");
        // Legacy multiplies rh.bid (100.00) by (1 + 8bp) => 100.08 > rh.bid (100.00)!
        assert!(q_leg.target_bid_px > rh.bid_px);

        legacy.immediate = ImmediateHedgePricingConfig {
            enabled: true,
            spread_floor_bps: 1.0,
            decouple_basis_ewma: true,
            min_rh_l1_depth_fraction: 1.0,
            ..ImmediateHedgePricingConfig::default()
        };
        let q_dec = compute_target_quotes(&legacy).expect("valid");
        assert!(q_dec.target_bid_px < rh.bid_px);
        assert!(q_dec.target_ask_px > rh.ask_px);
        assert!(q_dec.bid_open_allowed && q_dec.ask_open_allowed);

        // Signed negative floor (bounded wear offset by T5 -0.20bp rebate) works cleanly.
        legacy.immediate.spread_floor_bps = -0.15;
        let q_neg = compute_target_quotes(&legacy).expect("valid");
        assert!(q_neg.target_bid_px >= q_dec.target_bid_px);

        // Positive lead_beta impulse cannot breach immediate spread_floor_bps above RH BBO.
        legacy.immediate.spread_floor_bps = 1.0;
        legacy.lead_beta = 1.0;
        legacy.rh_slow_ewma_px = rh.mid() * 0.995; // +50bp RH upward impulse
        let q_lead = compute_target_quotes(&legacy).expect("valid");
        assert!(q_lead.target_bid_px <= rh.bid_px * (1.0 - 1.0 / 10_000.0) + 1e-9);
    }

    #[test]
    fn crossed_rh_book_returns_none_and_thin_rh_depth_blocks_open() {
        let arc = mk_book(99.98, 100.02, 5.0, 5.0);
        let crossed_rh = mk_book(100.02, 100.00, 5.0, 5.0);
        assert!(compute_target_quotes(&base_inp(arc, crossed_rh)).is_none());

        let thin_bid_rh = mk_book(100.00, 100.02, 0.5, 5.0);
        let mut inp = base_inp(arc, thin_bid_rh);
        inp.immediate = ImmediateHedgePricingConfig {
            enabled: true,
            spread_floor_bps: 0.5,
            decouple_basis_ewma: true,
            min_rh_l1_depth_fraction: 1.0, // requires $200 >= $50 fails on bid!
            ..ImmediateHedgePricingConfig::default()
        };
        let q = compute_target_quotes(&inp).expect("valid");
        assert!(!q.bid_open_allowed);
        assert!(q.ask_open_allowed);
    }

    #[test]
    fn carry_early_profit_exit_triggers_only_above_threshold() {
        let rh = mk_book(100.00, 100.02, 5.0, 5.0);
        // Long 1.0 Arcus / Short 1.0 RH locked +$0.04 (+4.0bp), closing at target_ask=100.01 vs rh.ask=100.02 (-1.0bp) => +3.0bp net.
        assert!(carry_early_profit_exit_ready(
            2.5, 1.0, 0.0, 0.04, rh, 99.99, 100.01, 0.0
        ));
        assert!(!carry_early_profit_exit_ready(
            3.5, 1.0, 0.0, 0.04, rh, 99.99, 100.01, 0.0
        ));
        // Unhedged transient residual blocks early exit.
        assert!(!carry_early_profit_exit_ready(
            2.5, 1.0, 0.5, 0.04, rh, 99.99, 100.01, 0.0
        ));
        // Short Arcus / Long RH symmetry: locked +$0.04 (+4.0bp), closing at target_bid=99.99 vs rh.bid=100.00 (+1.0bp) => +5.0bp net.
        assert!(carry_early_profit_exit_ready(
            4.5, -1.0, 0.0, 0.04, rh, 99.99, 100.01, 0.0
        ));
        // Positive basis with unfavorable target_bid=100.02 (> rh.bid=100.00 -> -2.0bp): +4.0 - 2.0 = +2.0bp < 2.5bp -> does NOT false-trigger.
        assert!(!carry_early_profit_exit_ready(
            2.5, -1.0, 0.0, 0.04, rh, 100.02, 100.04, 0.0
        ));
    }

    #[test]
    fn asymmetric_reducing_uses_basis_ewma_tracks_touch_while_opening_stays_floored() {
        let arc = mk_book(99.90, 99.93, 5.0, 5.0);
        let rh = mk_book(100.00, 100.02, 5.0, 5.0);
        let mut inp = base_inp(arc, rh);
        inp.basis_ewma_bps = -8.0; // Arcus trades at -8bp discount vs RH.
        inp.arc_confirmed_pos = 1.0; // Long Arcus => Ask is reducing, Bid is opening.
        inp.max_improve_ticks = 20;
        inp.immediate = ImmediateHedgePricingConfig {
            enabled: true,
            spread_floor_bps: 2.0,
            decouple_basis_ewma: true,
            reducing_uses_basis_ewma: true,
            reduce_spread_floor_bps: Some(0.0),
            ..ImmediateHedgePricingConfig::default()
        };
        let q = compute_target_quotes(&inp).expect("valid");
        // Opening bid remains decoupled + clamped below rh.bid * (1 - 2bp) = 99.98.
        assert!(q.target_bid_px <= 99.98 + 1e-9);
        // Reducing ask incorporates basis_ewma_bps (-8bp) + reduce_spread_floor_bps (0bp), tracking Arcus touch (~99.93) instead of resting at >= 100.04!
        assert!(q.target_ask_px < 100.00);
        assert!(q.target_ask_px >= arc.bid_px + inp.tick_size - 1e-9);

        // Symmetric control (reducing_uses_basis_ewma=false, reduce_spread_floor_bps=None) leaves ask clamped above rh.ask + 2bp = 100.04.
        inp.immediate.reducing_uses_basis_ewma = false;
        inp.immediate.reduce_spread_floor_bps = None;
        let q_sym = compute_target_quotes(&inp).expect("valid");
        assert!(q_sym.target_ask_px >= 100.04 - 1e-9);
    }
}
