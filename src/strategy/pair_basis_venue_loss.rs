//! Per-leg timestamped intra-window realized cash loss, hedged portfolio signed net-cash,
//! and unpriced loss-reserve attribution for [`PairBasisCoordinator`] (Milestone 19 Pillar 19A).
//!
//! - Isolated per-venue collateral (`unreconciled_venue_equity_deduction_usd`) uses strictly
//!   loss-only outflows (`fee + (-close_pnl).max(0)`) + unpriced reserves so an un-transferred
//!   gain on one venue can never inflate leverage/margin headroom on another venue.
//! - Portfolio-wide daily-loss equity (`unreconciled_slot_realized_loss_usd`, `P1-1`) uses
//!   signed per-leg net cash (crediting positive close PnL ONLY on balanced fully-hedged exits
//!   with valid dual-leg cost basis) so profitable hedged exits never trip false portfolio halts
//!   while asymmetric venue reconciliation still prevents transient single-sided gain inflation.
//! - Compact timestamped `Vec<(u64, f64)>` per leg (`P2-1`) prunes `ts <= obs_ms` so interleaved
//!   async REST polls never double-deduct already-reconciled fills.

#[path = "pair_basis_funding_loss.rs"]
mod funding_loss;

use super::{CycleFills, PairBasisCoordinator};
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_funding_ranking::FundingCarryRankingConfig;
use crate::strategy::pair_basis::FxQuote;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

fn leg_index(leg: LegRole) -> usize {
    usize::from(leg == LegRole::Hedge)
}

pub(super) fn push_nonneg_event(events: &mut Vec<(u64, f64)>, ts_ms: u64, delta: f64) {
    if delta == 0.0 {
        return;
    }
    let val = if delta.is_finite() && delta > 0.0 {
        delta
    } else {
        f64::INFINITY
    };
    if let Some(last) = events.last_mut()
        && last.0 == ts_ms
    {
        if !last.1.is_finite() || !val.is_finite() {
            last.1 = f64::INFINITY;
        } else {
            last.1 += val;
        }
    } else {
        events.push((ts_ms, val));
    }
}

pub(super) fn push_signed_event(events: &mut Vec<(u64, f64)>, ts_ms: u64, delta: f64) {
    if !delta.is_finite() || delta == 0.0 {
        return;
    }
    if let Some(last) = events.last_mut()
        && last.0 == ts_ms
    {
        last.1 += delta;
    } else {
        events.push((ts_ms, delta));
    }
}

fn sum_unreconciled(events: &[(u64, f64)], obs_ms: u64) -> f64 {
    events
        .iter()
        .filter(|&&(ts, _)| obs_ms == 0 || ts > obs_ms)
        .map(|&(_, v)| v)
        .sum()
}

fn sum_all(events: &[(u64, f64)]) -> f64 {
    events.iter().map(|&(_, v)| v).sum()
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Update opt-in funding-carry ranking & entry-floor policy enforced by live/shadow `entry_gate`
    /// and pre-dispatch `Guard::check` (`P1-2`).
    pub(crate) fn set_funding_carry_ranking(&mut self, cfg: FundingCarryRankingConfig) {
        self.funding_carry_ranking = cfg;
    }

    /// Apply `entry_gate` (block or clip downsize), post-downsize `min_carry_adjusted_edge_bps`
    /// floor (`P1-2`), and `entry_cooldown_until_ms` to candidate entries before signal/dispatch.
    #[allow(clippy::too_many_arguments)]
    pub(in super::super) fn apply_entry_gate_and_carry_floor(
        &mut self,
        action: &mut crate::strategy::basis_core::BasisCoreAction,
        eval_primary: &crate::strategy::basis_core::NormalizedLegBook,
        hedge_book: &crate::strategy::basis_core::NormalizedLegBook,
        floor_px: Option<Decimal>,
        regime: crate::strategy::kalman_basis::SessionRegime,
        funding_clock: Option<crate::strategy::basis_core::FundingClockSample>,
        now_ms: u64,
        slot_valuation: super::super::entry::SlotValuation,
        check_blocked: &mut super::super::entry::BlockCheck<'_>,
    ) -> Option<super::PairStepOutcome> {
        use crate::strategy::basis_core::BasisCoreAction;
        if !matches!(
            action,
            BasisCoreAction::EnterPairIoc { .. }
                | BasisCoreAction::Hold {
                    reason: super::super::FX_ENTRY_HOLD_REASON
                }
        ) {
            return None;
        }
        match check_blocked(now_ms, slot_valuation) {
            super::super::entry::EntryGateDecision::Block(reason) => {
                self.core.clear_undispatched_in_flight();
                return Some(super::PairStepOutcome::Hold {
                    reason: reason.to_owned(),
                });
            }
            super::super::entry::EntryGateDecision::AllowCapped(cap_usd) => {
                if matches!(action, BasisCoreAction::EnterPairIoc { .. })
                    && !self.core.downsize_enter_action(
                        action,
                        eval_primary,
                        hedge_book,
                        floor_px,
                        cap_usd,
                    )
                {
                    self.core.clear_undispatched_in_flight();
                    return Some(super::PairStepOutcome::Hold {
                        reason: "portfolio_notional_cap".to_owned(),
                    });
                }
            }
            super::super::entry::EntryGateDecision::Allow => {}
        }
        if !self.action_passes_funding_carry_floor(
            action,
            eval_primary,
            hedge_book,
            regime,
            funding_clock,
            now_ms,
        ) {
            self.core.clear_undispatched_in_flight();
            return Some(super::PairStepOutcome::Hold {
                reason: "funding_carry_edge_below_min".to_owned(),
            });
        }
        if now_ms < self.entry_cooldown_until_ms {
            self.core.clear_undispatched_in_flight();
            self.metrics.cooldown_blocks += 1;
            return Some(super::PairStepOutcome::Hold {
                reason: "orphan_unwind_cooldown".to_owned(),
            });
        }
        None
    }

    /// Enforce `funding_carry_ranking.min_carry_adjusted_edge_bps` on a (possibly downsized)
    /// `EnterPairIoc` action before signal/dispatch accounting (`P1-2`).
    pub(super) fn action_passes_funding_carry_floor(
        &self,
        action: &crate::strategy::basis_core::BasisCoreAction,
        eval_primary: &crate::strategy::basis_core::NormalizedLegBook,
        hedge_book: &crate::strategy::basis_core::NormalizedLegBook,
        regime: crate::strategy::kalman_basis::SessionRegime,
        funding_clock: Option<crate::strategy::basis_core::FundingClockSample>,
        now_ms: u64,
    ) -> bool {
        let crate::strategy::basis_core::BasisCoreAction::EnterPairIoc {
            direction_primary_buy,
            qty,
            primary_limit_px,
            hedge_limit_px,
            req_edge_bp,
            ..
        } = *action
        else {
            return true;
        };
        super::super::entry::entry_passes_funding_carry_floor(
            &self.funding_carry_ranking,
            self.core.config(),
            regime,
            eval_primary,
            hedge_book,
            direction_primary_buy,
            primary_limit_px,
            hedge_limit_px,
            qty,
            req_edge_bp,
            funding_clock,
            now_ms,
        )
    }

    /// Book a conservative unpriced loss reserve attributed to `leg` (updating both per-leg
    /// timestamped events and slot-wide intra-window reserve totals).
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
        push_nonneg_event(
            &mut self.metrics.intra_window_unpriced_reserve_events_by_leg[idx],
            done_ms,
            reserve_usd,
        );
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
        for events in &mut self.metrics.intra_window_unpriced_reserve_events_by_leg {
            push_nonneg_event(events, done_ms, reserve_usd);
        }
    }

    /// Update per-leg USD cost basis and record:
    /// 1. Strictly loss-only realized outflows (fees + negative close PnL) for isolated venue caps.
    /// 2. Signed per-leg net cash for portfolio-wide daily-loss equity (crediting positive close
    ///    PnL ONLY when `allow_positive_portfolio_credit` is true on a balanced hedged close).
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
        allow_positive_portfolio_credit: bool,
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
        let fee_usd = if fee_bps.is_finite() && fee_bps > 0.0 {
            let f = qty_f * unit_usd * (fee_bps / 10_000.0);
            if f.is_finite() && f > 0.0 { f } else { 0.0 }
        } else {
            0.0
        };
        let mut realized_pnl = 0.0_f64;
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
                let pnl = close_f * (unit_usd - prev_avg) * close_sign;
                if pnl.is_finite() {
                    realized_pnl = pnl;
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

        let venue_loss_usd = fee_usd + (-realized_pnl).max(0.0);
        if venue_loss_usd.is_finite() && venue_loss_usd > 0.0 {
            push_nonneg_event(
                &mut self.metrics.intra_window_realized_loss_events_by_leg[idx],
                done_ms,
                venue_loss_usd,
            );
        }
        let port_pnl = if allow_positive_portfolio_credit {
            realized_pnl
        } else {
            realized_pnl.min(0.0)
        };
        push_signed_event(
            &mut self.metrics.intra_window_signed_net_cash_events_by_leg[idx],
            done_ms,
            port_pnl - fee_usd,
        );
    }

    /// Attribute per-leg fees, orphan entry-unwind round-trip losses, and close PnL from a
    /// completed [`CycleFills`] step to both isolated venue loss ledgers and portfolio net-cash.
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

        // Credit positive close PnL into portfolio signed net cash ONLY when this cycle is a
        // balanced, fully hedged, dual-priced reduction against valid opposite-signed cost bases.
        let idx1 = leg_index(fills.first_leg);
        let idx2 = leg_index(fills.first_leg.other());
        let (q1, avg1) = self.metrics.leg_open_pos_cost_usd[idx1];
        let (q2, avg2) = self.metrics.leg_open_pos_cost_usd[idx2];
        let balanced_hedged_close = fills.first.0 > Decimal::ZERO
            && fills.first.0 == fills.second.0
            && fills.entry_unwound.is_zero()
            && fx1.is_some()
            && fx2.is_some()
            && fills.first.1.is_some_and(|p| p > Decimal::ZERO)
            && fills.second.1.is_some_and(|p| p > Decimal::ZERO)
            && !q1.is_zero()
            && !q2.is_zero()
            && (q1 > Decimal::ZERO) != (q2 > Decimal::ZERO)
            && (q1 > Decimal::ZERO) != fills.first_buy
            && (q2 > Decimal::ZERO) != !fills.first_buy
            && fills.first.0 <= q1.abs()
            && fills.second.0 <= q2.abs()
            && avg1.is_finite()
            && avg1 > 0.0
            && avg2.is_finite()
            && avg2 > 0.0;

        self.record_priced_leg_fill_loss(
            fills.first_leg,
            fills.first_buy,
            fills.first.0,
            fills.first.1,
            fx1,
            first_bp,
            done_ms,
            balanced_hedged_close,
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
                false,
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
            balanced_hedged_close,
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

    /// Prune timestamped intra-window realized losses, signed net cash, and per-leg unpriced
    /// reserves at or before an authoritative `obs_ms` venue account watermark (`P2-1`).
    pub(crate) fn clear_reconciled_leg_intra_state(&mut self, leg: LegRole, obs_ms: u64) {
        if obs_ms == 0 {
            return;
        }
        let idx = leg_index(leg);
        self.metrics.last_reconciled_obs_ms[idx] =
            self.metrics.last_reconciled_obs_ms[idx].max(obs_ms);
        self.metrics.intra_window_realized_loss_events_by_leg[idx].retain(|&(ts, _)| ts > obs_ms);
        self.metrics.intra_window_signed_net_cash_events_by_leg[idx].retain(|&(ts, _)| ts > obs_ms);
        self.metrics.intra_window_unpriced_reserve_events_by_leg[idx]
            .retain(|&(ts, _)| ts > obs_ms);
        if self.metrics.unpaired_funding_settlement_by_leg[idx]
            .is_some_and(|(ts, _, _)| ts <= obs_ms)
        {
            self.metrics.unpaired_funding_settlement_by_leg[idx] = None;
        }
    }

    /// Sync per-leg cost basis and atomically commit reconciled equity & intra-window loss
    /// pruning behind a strict dual-authoritative monotonic `observed_at_ms` fence (`P1-1`).
    ///
    /// In single-pair mode (`!self.portfolio_managed_daily_loss`), `last_reconciled_equity_usd`
    /// and per-leg intra-window loss pruning update ONLY together when BOTH legs are authoritative,
    /// finite, positive-sum, timestamped (`> 0`), and non-regressing (`>= last_reconciled_obs_ms`).
    pub(crate) fn commit_reconciled_accounts_equity_and_intra_state(
        &mut self,
        p_acct: &crate::runtime::venue_port::VenueAccountState,
        h_acct: &crate::runtime::venue_port::VenueAccountState,
        post_now: u64,
    ) {
        self.sync_leg_cost_basis_after_reconcile(p_acct.position_qty, h_acct.position_qty);
        let total_eq = p_acct.equity_usd + h_acct.equity_usd;
        let dual_auth_positive = p_acct.is_authoritative
            && h_acct.is_authoritative
            && p_acct.equity_usd.is_finite()
            && h_acct.equity_usd.is_finite()
            && total_eq.is_finite()
            && total_eq > 0.0;
        let p_prev = self.metrics.last_reconciled_obs_ms[0];
        let h_prev = self.metrics.last_reconciled_obs_ms[1];
        if !self.portfolio_managed_daily_loss {
            let monotonic_ts = p_acct.observed_at_ms > 0
                && h_acct.observed_at_ms > 0
                && p_acct.observed_at_ms >= p_prev
                && h_acct.observed_at_ms >= h_prev;
            if dual_auth_positive && monotonic_ts {
                self.metrics.last_reconciled_equity_usd = total_eq;
                self.clear_reconciled_leg_intra_state(LegRole::Primary, p_acct.observed_at_ms);
                self.clear_reconciled_leg_intra_state(LegRole::Hedge, h_acct.observed_at_ms);
                let need_ms = self.metrics.last_unpriced_reserve_ms;
                if p_acct.observed_at_ms >= need_ms && h_acct.observed_at_ms >= need_ms {
                    self.clear_intra_window_unpriced_reserve(
                        post_now
                            .max(p_acct.observed_at_ms)
                            .max(h_acct.observed_at_ms),
                    );
                }
            }
        } else if dual_auth_positive
            && (p_prev == 0 || p_acct.observed_at_ms >= p_prev)
            && (h_prev == 0 || h_acct.observed_at_ms >= h_prev)
        {
            self.metrics.last_reconciled_equity_usd = total_eq;
        }
    }

    /// Synchronize the portfolio telemetry's latest authoritative venue observation watermarks
    /// before stepping a slot so `slot_valuation()` computes same-tick deduction deltas at the
    /// exact same watermarks captured by `entry_gate` (`P1-2`).
    pub(crate) fn set_portfolio_venue_obs_ms(&mut self, p_obs: u64, h_obs: u64) {
        self.metrics.portfolio_venue_obs_ms = [p_obs, h_obs];
    }

    /// Snapshot this slot's current `(primary_venue_ded, hedge_venue_ded, portfolio_ded)` at
    /// `(p_obs, h_obs)` for zero-borrow intra-tick deduction delta propagation (`P1-2`).
    pub(crate) fn slot_deduction_snapshot(&self, p_obs: u64, h_obs: u64) -> (f64, f64, f64) {
        let p_venue = self.cfg.primary.venue.as_str();
        let h_venue = self.cfg.hedge.venue.as_str();
        let p_ded = self.unreconciled_venue_equity_deduction_usd(p_venue, p_obs);
        let h_ded = self.unreconciled_venue_equity_deduction_usd(h_venue, h_obs);
        let port_ded = self.metrics.intra_window_unpriced_reserve_usd
            + self.unreconciled_slot_realized_loss_usd(p_obs, h_obs);
        (p_ded, h_ded, port_ded)
    }

    /// Un-reconciled isolated-venue equity deduction (loss-only realized outflows + unpriced
    /// reserves) attributed by this slot to `venue`, summing only events with `ts > obs_ms`
    /// (`obs_ms == 0` keeps all events active).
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
        let mut unpriced = 0.0_f64;
        let mut loss = 0.0_f64;
        if p_hit {
            unpriced += sum_unreconciled(
                &self.metrics.intra_window_unpriced_reserve_events_by_leg[0],
                venue_observed_ms,
            );
            loss += sum_unreconciled(
                &self.metrics.intra_window_realized_loss_events_by_leg[0],
                venue_observed_ms,
            );
        }
        if h_hit {
            unpriced += sum_unreconciled(
                &self.metrics.intra_window_unpriced_reserve_events_by_leg[1],
                venue_observed_ms,
            );
            loss += sum_unreconciled(
                &self.metrics.intra_window_realized_loss_events_by_leg[1],
                venue_observed_ms,
            );
        }
        if p_hit && h_hit {
            let slot_tot = self.metrics.intra_window_unpriced_reserve_usd;
            if unpriced.is_finite() && slot_tot.is_finite() {
                unpriced = unpriced.min(slot_tot.max(0.0));
            }
        }
        unpriced + loss
    }

    /// Portfolio-wide un-reconciled net realized drawdown for `DailyLossGuard` (`P1-1`):
    /// nets hedged counter-leg close gains against losing-leg drawdowns (`(-(net_p + net_h)).max(0)`)
    /// so profitable hedged exits never trip false portfolio halts while asymmetric venue polling
    /// still blocks transient single-sided gain inflation.
    pub(crate) fn unreconciled_slot_realized_loss_usd(&self, p_obs_ms: u64, h_obs_ms: u64) -> f64 {
        let net_p = sum_unreconciled(
            &self.metrics.intra_window_signed_net_cash_events_by_leg[0],
            p_obs_ms,
        );
        let net_h = sum_unreconciled(
            &self.metrics.intra_window_signed_net_cash_events_by_leg[1],
            h_obs_ms,
        );
        let combined = net_p + net_h;
        if !combined.is_finite() {
            f64::INFINITY
        } else {
            (-combined).max(0.0)
        }
    }

    /// O(1)-ish summary of this slot's intra-window loss & unpriced reserve state for intra-sweep
    /// sibling change detection (`SlotSiblingState`).
    pub(crate) fn total_intra_equity_deduction_usd(&self) -> f64 {
        self.metrics.intra_window_unpriced_reserve_usd
            + sum_all(&self.metrics.intra_window_realized_loss_events_by_leg[0])
            + sum_all(&self.metrics.intra_window_realized_loss_events_by_leg[1])
    }
}
