//! Per-leg intra-window realized cash loss and unpriced loss-reserve attribution for
//! [`PairBasisCoordinator`] (Milestone 19 Pillar 19A).
//!
//! Tracks monotonic loss-only equity outflows per leg (fees + realized close losses + orphan
//! entry-unwind losses + conservative unpriced reserves) until each leg's venue delivers an
//! authoritative account snapshot with `observed_at_ms >= last_loss_ms`, matching replay
//! Pillar 18A's dynamic per-venue equity contraction between REST account polls.

use super::{CycleFills, PairBasisCoordinator};
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::pair_basis::FxQuote;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

fn leg_index(leg: LegRole) -> usize {
    usize::from(leg == LegRole::Hedge)
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Book a conservative unpriced loss reserve attributed to `leg` (updating both per-leg and
    /// slot-wide intra-window reserve totals).
    pub(super) fn book_leg_unpriced_loss_reserve(
        &mut self,
        leg: LegRole,
        reserve_usd: f64,
        done_ms: u64,
    ) {
        if reserve_usd == 0.0 {
            return;
        }
        let idx = leg_index(leg);
        self.metrics.last_unpriced_reserve_ms_by_leg[idx] =
            self.metrics.last_unpriced_reserve_ms_by_leg[idx].max(done_ms);
        if reserve_usd.is_finite() && reserve_usd > 0.0 {
            self.metrics.intra_window_unpriced_reserve_by_leg_usd[idx] += reserve_usd;
        } else {
            self.metrics.intra_window_unpriced_reserve_by_leg_usd[idx] = f64::INFINITY;
        }
        self.metrics.leg_open_pos_cost_usd[idx] = (Decimal::ZERO, 0.0);
        self.book_unpriced_loss_reserve(reserve_usd, done_ms);
    }

    /// Conservatively attribute a scalar unpriced reserve (e.g. restored from `CashGuardStore`
    /// after restart or seeded in tests) to BOTH legs until each venue reconciles cleanly.
    pub(crate) fn book_scalar_unpriced_reserve_both_legs(
        &mut self,
        reserve_usd: f64,
        done_ms: u64,
    ) {
        if reserve_usd == 0.0 {
            return;
        }
        for idx in 0..2 {
            self.metrics.last_unpriced_reserve_ms_by_leg[idx] =
                self.metrics.last_unpriced_reserve_ms_by_leg[idx].max(done_ms);
            if reserve_usd.is_finite() && reserve_usd > 0.0 {
                self.metrics.intra_window_unpriced_reserve_by_leg_usd[idx] =
                    self.metrics.intra_window_unpriced_reserve_by_leg_usd[idx].max(reserve_usd);
            } else {
                self.metrics.intra_window_unpriced_reserve_by_leg_usd[idx] = f64::INFINITY;
            }
        }
    }

    fn book_leg_realized_loss(&mut self, idx: usize, loss_usd: f64, done_ms: u64) {
        if !loss_usd.is_finite() || loss_usd <= 0.0 {
            return;
        }
        self.metrics.intra_window_realized_loss_by_leg_usd[idx] += loss_usd;
        self.metrics.last_realized_loss_ms_by_leg[idx] =
            self.metrics.last_realized_loss_ms_by_leg[idx].max(done_ms);
    }

    /// Update per-leg USD cost basis and record conservative loss-only realized equity outflows
    /// (taker/maker fees + negative close PnL; never inflates equity on un-reconciled gains).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_priced_leg_fill_loss(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        avg_px: Option<Decimal>,
        fx_usd: Option<Decimal>,
        fee_bps: f64,
        done_ms: u64,
    ) {
        if qty <= Decimal::ZERO {
            return;
        }
        let idx = leg_index(leg);
        let unit_usd = avg_px
            .filter(|p| *p > Decimal::ZERO)
            .and_then(|p| fx_usd.filter(|f| *f > Decimal::ZERO)?.checked_mul(p))
            .and_then(|u| u.to_f64())
            .filter(|u| u.is_finite() && *u > 0.0);
        let Some(unit_usd) = unit_usd else {
            self.metrics.leg_open_pos_cost_usd[idx] = (Decimal::ZERO, 0.0);
            return;
        };
        let Some(qty_f) = qty.to_f64().filter(|q| q.is_finite() && *q > 0.0) else {
            self.metrics.leg_open_pos_cost_usd[idx] = (Decimal::ZERO, 0.0);
            return;
        };
        let mut loss_usd = 0.0_f64;
        if fee_bps.is_finite() && fee_bps > 0.0 {
            let fee_usd = qty_f * unit_usd * (fee_bps / 10_000.0);
            if fee_usd.is_finite() && fee_usd > 0.0 {
                loss_usd += fee_usd;
            }
        }
        let signed_delta = if is_buy { qty } else { -qty };
        let (prev_qty, prev_avg) = self.metrics.leg_open_pos_cost_usd[idx];
        if prev_qty.is_zero() || (prev_qty > Decimal::ZERO) == is_buy {
            let prev_abs = prev_qty.abs().to_f64().unwrap_or(0.0);
            let next_abs = prev_abs + qty_f;
            let next_avg = if prev_abs > 0.0 && prev_avg.is_finite() && prev_avg > 0.0 {
                (prev_abs * prev_avg + qty_f * unit_usd) / next_abs
            } else {
                unit_usd
            };
            self.metrics.leg_open_pos_cost_usd[idx] = (prev_qty + signed_delta, next_avg);
        } else {
            let close_qty = qty.min(prev_qty.abs());
            if prev_avg.is_finite()
                && prev_avg > 0.0
                && let Some(close_f) = close_qty.to_f64().filter(|v| v.is_finite() && *v > 0.0)
            {
                let close_sign = if prev_qty > Decimal::ZERO { 1.0 } else { -1.0 };
                let realized_pnl = close_f * (unit_usd - prev_avg) * close_sign;
                if realized_pnl.is_finite() && realized_pnl < 0.0 {
                    loss_usd += -realized_pnl;
                }
            }
            let next_qty = prev_qty + signed_delta;
            let next_avg = if next_qty.is_zero() {
                0.0
            } else if (next_qty > Decimal::ZERO) != (prev_qty > Decimal::ZERO) {
                unit_usd
            } else {
                prev_avg
            };
            self.metrics.leg_open_pos_cost_usd[idx] = (next_qty, next_avg);
        }
        self.book_leg_realized_loss(idx, loss_usd, done_ms);
    }

    /// Attribute per-leg fees, orphan entry-unwind round-trip losses, and close PnL losses from
    /// a completed [`CycleFills`] step directly to each leg's venue.
    pub(super) fn record_paired_leg_losses(
        &mut self,
        fills: CycleFills,
        requires_peg: bool,
        effective_fx: Option<FxQuote>,
        done_ms: u64,
    ) {
        let rates = if requires_peg {
            effective_fx.and_then(|fx| {
                let p = Decimal::from_f64(fx.primary_usd)?;
                let h = Decimal::from_f64(fx.hedge_usd)?;
                (p > Decimal::ZERO && h > Decimal::ZERO).then_some((p, h))
            })
        } else {
            Some((Decimal::ONE, Decimal::ONE))
        };
        let (p_fx, h_fx) = rates.unzip();
        let (first_spec, second_spec, fx1, fx2) = match fills.first_leg {
            LegRole::Primary => (&self.cfg.primary, &self.cfg.hedge, p_fx, h_fx),
            LegRole::Hedge => (&self.cfg.hedge, &self.cfg.primary, h_fx, p_fx),
        };
        let first_bp = if fills.passive {
            first_spec.maker_fee_bps
        } else {
            first_spec.taker_fee_bps
        };
        let first_taker_bp = first_spec.taker_fee_bps;
        let second_taker_bp = second_spec.taker_fee_bps;

        self.record_priced_leg_fill_loss(
            fills.first_leg,
            fills.first_buy,
            fills.first.0,
            fills.first.1,
            fx1,
            first_bp,
            done_ms,
        );
        if fills.entry_unwound > Decimal::ZERO {
            self.record_priced_leg_fill_loss(
                fills.first_leg,
                !fills.first_buy,
                fills.entry_unwound,
                fills.unwind_avg_px,
                fx1,
                first_taker_bp,
                done_ms,
            );
        }
        self.record_priced_leg_fill_loss(
            fills.first_leg.other(),
            !fills.first_buy,
            fills.second.0,
            fills.second.1,
            fx2,
            second_taker_bp,
            done_ms,
        );
    }

    /// Invalidate per-leg cost basis whenever external exchange reconciliation observes a
    /// different position quantity so out-of-band position changes never fabricate close PnL.
    pub(crate) fn sync_leg_cost_basis_after_reconcile(&mut self, p_qty: Decimal, h_qty: Decimal) {
        if self.metrics.leg_open_pos_cost_usd[0].0 != p_qty {
            self.metrics.leg_open_pos_cost_usd[0] = (Decimal::ZERO, 0.0);
        }
        if self.metrics.leg_open_pos_cost_usd[1].0 != h_qty {
            self.metrics.leg_open_pos_cost_usd[1] = (Decimal::ZERO, 0.0);
        }
    }

    /// Clear a leg's intra-window realized losses and per-leg unpriced reserve once its venue
    /// delivers an authoritative account snapshot at `obs_ms >= last_*_ms`.
    pub(crate) fn clear_reconciled_leg_intra_state(&mut self, leg: LegRole, obs_ms: u64) {
        if obs_ms == 0 {
            return;
        }
        let idx = leg_index(leg);
        if self.metrics.last_realized_loss_ms_by_leg[idx] > 0
            && obs_ms >= self.metrics.last_realized_loss_ms_by_leg[idx]
        {
            self.metrics.intra_window_realized_loss_by_leg_usd[idx] = 0.0;
            self.metrics.last_realized_loss_ms_by_leg[idx] = 0;
        }
        if self.metrics.last_unpriced_reserve_ms_by_leg[idx] > 0
            && obs_ms >= self.metrics.last_unpriced_reserve_ms_by_leg[idx]
        {
            self.metrics.intra_window_unpriced_reserve_by_leg_usd[idx] = 0.0;
            self.metrics.last_unpriced_reserve_ms_by_leg[idx] = 0;
        }
    }

    /// Sync per-leg cost basis and (in single-pair mode) clear reconciled per-leg intra-window
    /// realized losses / unpriced reserves after venue account reconciliation.
    pub(crate) fn sync_reconciled_accounts_intra_state(
        &mut self,
        p_acct: &crate::runtime::venue_port::VenueAccountState,
        h_acct: &crate::runtime::venue_port::VenueAccountState,
    ) {
        self.sync_leg_cost_basis_after_reconcile(p_acct.position_qty, h_acct.position_qty);
        if !self.portfolio_managed_daily_loss {
            if p_acct.is_authoritative {
                self.clear_reconciled_leg_intra_state(LegRole::Primary, p_acct.observed_at_ms);
            }
            if h_acct.is_authoritative {
                self.clear_reconciled_leg_intra_state(LegRole::Hedge, h_acct.observed_at_ms);
            }
        }
    }

    /// Un-reconciled equity deduction (unpriced loss reserves + realized cash losses) attributed
    /// by this slot to `venue`, active until `venue_observed_ms >= last_*_ms` (`obs == 0` stays
    /// conservatively active).
    pub(crate) fn unreconciled_venue_equity_deduction_usd(
        &self,
        venue: &str,
        venue_observed_ms: u64,
    ) -> f64 {
        let p_hit = self.cfg.primary.venue.as_str() == venue;
        let h_hit = self.cfg.hedge.venue.as_str() == venue;
        if !p_hit && !h_hit {
            return 0.0;
        }
        let leg_unpriced = |idx: usize| -> f64 {
            let r = self.metrics.intra_window_unpriced_reserve_by_leg_usd[idx];
            let ms = self.metrics.last_unpriced_reserve_ms_by_leg[idx];
            if (r > 0.0 || !r.is_finite()) && (venue_observed_ms == 0 || venue_observed_ms < ms) {
                r
            } else {
                0.0
            }
        };
        let leg_loss = |idx: usize| -> f64 {
            let l = self.metrics.intra_window_realized_loss_by_leg_usd[idx];
            let ms = self.metrics.last_realized_loss_ms_by_leg[idx];
            if (l > 0.0 || !l.is_finite()) && (venue_observed_ms == 0 || venue_observed_ms < ms) {
                l
            } else {
                0.0
            }
        };
        let mut unpriced = 0.0_f64;
        let mut loss = 0.0_f64;
        if p_hit {
            unpriced += leg_unpriced(0);
            loss += leg_loss(0);
        }
        if h_hit {
            unpriced += leg_unpriced(1);
            loss += leg_loss(1);
        }
        if p_hit && h_hit {
            let slot_tot = self.metrics.intra_window_unpriced_reserve_usd;
            if unpriced.is_finite() && slot_tot.is_finite() {
                unpriced = unpriced.min(slot_tot.max(0.0));
            }
        }
        unpriced + loss
    }

    /// Total un-reconciled realized cash losses across both legs for portfolio-wide equity checks.
    pub(crate) fn unreconciled_slot_realized_loss_usd(&self, p_obs_ms: u64, h_obs_ms: u64) -> f64 {
        let active = |idx: usize, obs: u64| -> f64 {
            let l = self.metrics.intra_window_realized_loss_by_leg_usd[idx];
            let ms = self.metrics.last_realized_loss_ms_by_leg[idx];
            if (l > 0.0 || !l.is_finite()) && (obs == 0 || obs < ms) {
                l
            } else {
                0.0
            }
        };
        active(0, p_obs_ms) + active(1, h_obs_ms)
    }

    /// O(1) summary of this slot's intra-window loss & unpriced reserve state for intra-sweep
    /// sibling change detection (`SlotSiblingState`).
    pub(crate) fn total_intra_equity_deduction_usd(&self) -> f64 {
        self.metrics.intra_window_unpriced_reserve_usd
            + self.metrics.intra_window_realized_loss_by_leg_usd[0]
            + self.metrics.intra_window_realized_loss_by_leg_usd[1]
    }
}
