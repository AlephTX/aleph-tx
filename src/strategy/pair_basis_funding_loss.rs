//! Per-leg intra-window funding-settlement boundary tracking and conservative equity deduction
//! for [`PairBasisCoordinator`] (Milestone 20 Pillar 20A).
//!
//! - Tracks each leg's upcoming `next_settlement_ms` independently via `VenuePort::try_read_funding_sample`
//!   so staggered (`:00` vs `:30`) and heterogeneous (`8h` vs `1h`) schedules work without single-leg
//!   feed failure masking the counter-leg.
//! - Isolated per-venue collateral (`intra_window_realized_loss_events_by_leg`) records strictly
//!   loss-only outflows timestamped at `settlement_ms`, automatically expiring as soon as that
//!   venue's authoritative REST account poll returns `observed_at_ms >= settlement_ms`.
//! - Portfolio-wide `DailyLossGuard` (`intra_window_signed_net_cash_events_by_leg`) pairs opposite-
//!   signed open legs settling within `funding_settlement_sync_tol_ms` and caps positive counter-leg
//!   credits at the paying leg's outflow (`net_p + net_h <= 0`), preventing both false halts on
//!   hedged funding prints and unverified indicative surplus from masking realized fill losses.

use super::{PairBasisCoordinator, push_nonneg_event, push_signed_event};
use crate::runtime::venue_port::VenuePort;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::FxQuote;
use crate::strategy::pair_basis::market_meta::validate_leg_funding;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Observe per-leg funding clocks before stepping a portfolio slot, booking any crossed
    /// settlement boundary on open inventory using fast books (or a fresh cached mid) so the
    /// slot's own entry gate and remaining siblings see the deducted venue/portfolio equity
    /// immediately.
    ///
    /// Leaves a due non-zero settlement untouched if neither fast books nor a fresh cached mid
    /// are available so `evaluate_tick` can price it right after async book fetches.
    pub(crate) fn observe_pre_step_funding_settlements<F>(
        &mut self,
        now_ms: u64,
        fx_provider: &mut F,
    ) where
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        if now_ms == 0 {
            return;
        }
        let invs = [self.core.inv_primary(), self.core.inv_hedge()];
        let need_marks = (0..2).any(|idx| {
            !invs[idx].is_zero()
                && self.metrics.pending_leg_funding[idx]
                    .is_some_and(|(settle_ms, _, _)| now_ms >= settle_ms)
        });
        let marks = if need_marks {
            self.resolve_fast_funding_marks_usd(now_ms, fx_provider)
        } else {
            [None, None]
        };
        self.observe_leg_funding_settlements_core(now_ms, marks, true);
    }

    /// Observe per-leg funding clocks during `evaluate_tick` using freshly fetched books and
    /// validated USD FX quotes (pre-action inventory), booking any crossed open-leg settlements.
    pub(in super::super::super) fn observe_leg_funding_settlements_with_books(
        &mut self,
        now_ms: u64,
        raw_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        trusted_fx: Option<FxQuote>,
    ) {
        if now_ms == 0 {
            return;
        }
        let marks = self.books_funding_marks_usd(raw_primary, hedge_book, trusted_fx);
        self.observe_leg_funding_settlements_core(now_ms, marks, false);
    }

    /// Observe per-leg funding clocks during non-blocking passive exits using the cached mid.
    pub(in crate::strategy::pair_basis) fn observe_leg_funding_settlements_with_cached_mark(
        &mut self,
        now_ms: u64,
    ) {
        if now_ms == 0 {
            return;
        }
        let cached = (self.book_order.last_mid.mid_px.is_finite()
            && self.book_order.last_mid.mid_px > 0.0)
            .then_some(self.book_order.last_mid.mid_px);
        self.observe_leg_funding_settlements_core(now_ms, [cached, cached], false);
    }

    fn books_funding_marks_usd(
        &self,
        raw_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        trusted_fx: Option<FxQuote>,
    ) -> [Option<f64>; 2] {
        let mid_f64 = |b: &NormalizedLegBook| {
            let bid = b.bid_px.to_f64()?;
            let ask = b.ask_px.to_f64()?;
            (bid.is_finite() && ask.is_finite() && bid > 0.0 && ask >= bid)
                .then_some(0.5 * (bid + ask))
        };
        let raw_p = mid_f64(raw_primary);
        let raw_h = mid_f64(hedge_book);
        let cached = (self.book_order.last_mid.mid_px.is_finite()
            && self.book_order.last_mid.mid_px > 0.0)
            .then_some(self.book_order.last_mid.mid_px);
        if self.audit.requires_cross_stablecoin_peg {
            if let Some(fx) = trusted_fx
                && fx.primary_usd.is_finite()
                && fx.primary_usd > 0.0
                && fx.hedge_usd.is_finite()
                && fx.hedge_usd > 0.0
            {
                let pm = raw_p
                    .map(|m| m * fx.primary_usd)
                    .filter(|v| v.is_finite() && *v > 0.0);
                let hm = raw_h
                    .map(|m| m * fx.hedge_usd)
                    .filter(|v| v.is_finite() && *v > 0.0);
                return [pm.or(hm).or(cached), hm.or(pm).or(cached)];
            }
            let fb = raw_h.or(cached);
            return [fb, fb];
        }
        [raw_p.or(raw_h).or(cached), raw_h.or(raw_p).or(cached)]
    }

    fn resolve_fast_funding_marks_usd<F>(
        &self,
        now_ms: u64,
        fx_provider: &mut F,
    ) -> [Option<f64>; 2]
    where
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        if self.primary.has_fast_book_feed()
            && self.hedge.has_fast_book_feed()
            && let (Some(p_book), Some(h_book)) = (
                self.primary.try_read_fast_book(now_ms),
                self.hedge.try_read_fast_book(now_ms),
            )
            && self
                .core
                .config()
                .book_problem(now_ms, &p_book, &h_book)
                .is_none()
        {
            let trusted_fx = if self.audit.requires_cross_stablecoin_peg {
                let fx = fx_provider(
                    &self.audit.primary_settlement,
                    &self.audit.hedge_settlement,
                    now_ms,
                );
                self.cfg
                    .resolve_fx(true, fx, now_ms)
                    .ok()
                    .filter(|r| !r.parity_fallback && r.entry_block_reason.is_none())
                    .and(fx)
            } else {
                None
            };
            return self.books_funding_marks_usd(&p_book, &h_book, trusted_fx);
        }
        let fresh_cached = self
            .book_order
            .last_mid
            .valid_window(self.core.config())
            .is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi)
            .then_some(self.book_order.last_mid.mid_px)
            .filter(|m| m.is_finite() && *m > 0.0);
        [fresh_cached, fresh_cached]
    }

    fn observe_leg_funding_settlements_core(
        &mut self,
        now_ms: u64,
        marks_usd: [Option<f64>; 2],
        defer_if_missing_mark: bool,
    ) {
        let max_age = self.cfg.market_meta.max_funding_sample_age_ms;
        let samples = [
            self.primary
                .try_read_funding_sample(now_ms)
                .and_then(|s| validate_leg_funding(s, now_ms, max_age)),
            self.hedge
                .try_read_funding_sample(now_ms)
                .and_then(|s| validate_leg_funding(s, now_ms, max_age)),
        ];
        let invs = [self.core.inv_primary(), self.core.inv_hedge()];

        // 1. Refresh latched pre-settlement rate if the live sample still targets the same boundary.
        for idx in 0..2 {
            if let (Some(sample), Some((settle_ms, rate, sampled_ms))) =
                (samples[idx], self.metrics.pending_leg_funding[idx].as_mut())
                && sample.next_settlement_ms == *settle_ms
                && sample.sampled_at_ms >= *sampled_ms
            {
                *rate = sample.rate_bps_per_period;
                *sampled_ms = sample.sampled_at_ms;
            }
        }

        // 2. Fire any latched settlement boundary crossed at `now_ms >= settle_ms`.
        let mut fired: [Option<(u64, Decimal, f64)>; 2] = [None, None];
        for idx in 0..2 {
            let Some((settle_ms, rate_bps, sampled_ms)) = self.metrics.pending_leg_funding[idx]
            else {
                continue;
            };
            if now_ms < settle_ms {
                continue;
            }
            let inv = invs[idx];
            if defer_if_missing_mark && !inv.is_zero() && marks_usd[idx].is_none() {
                continue;
            }
            self.metrics.pending_leg_funding[idx] = None;
            if settle_ms <= self.metrics.last_booked_funding_settlement_ms[idx] {
                continue;
            }
            self.metrics.last_booked_funding_settlement_ms[idx] = settle_ms;
            if inv.is_zero()
                || settle_ms <= self.metrics.last_reconciled_obs_ms[idx]
                || settle_ms.saturating_sub(sampled_ms) > max_age
            {
                continue;
            }
            if let (Some(inv_f), Some(mark)) = (
                inv.to_f64().filter(|v| v.is_finite() && *v != 0.0),
                marks_usd[idx].filter(|m| m.is_finite() && *m > 0.0),
            ) {
                let cash_usd = -inv_f * mark * (rate_bps / 10_000.0);
                if cash_usd.is_finite() {
                    fired[idx] = Some((settle_ms, inv, cash_usd));
                }
            }
        }

        // 3. Book strictly loss-only outflows to isolated venue caps and capped hedged net cash
        //    to portfolio-wide DailyLossGuard (handling both same-tick and within-sync-tol
        //    counter-leg settlements without premature or unverified surplus credit).
        for (idx, item) in fired.iter().enumerate() {
            let Some((settle_ms, _, cash_usd)) = *item else {
                continue;
            };
            self.metrics.intra_window_funding_settlements += 1;
            if cash_usd < 0.0 {
                let loss = -cash_usd;
                push_nonneg_event(
                    &mut self.metrics.intra_window_realized_loss_events_by_leg[idx],
                    settle_ms,
                    loss,
                );
                self.metrics.est_intra_window_funding_loss_usd += loss;
            }
        }
        self.book_portfolio_funding_signed_cash(fired);

        // 4. Latch the nearest strictly-future settlement boundary on each leg.
        for (idx, sample_opt) in samples.into_iter().enumerate() {
            let Some(sample) = sample_opt else {
                continue;
            };
            if sample.next_settlement_ms <= now_ms
                || sample.next_settlement_ms <= self.metrics.last_booked_funding_settlement_ms[idx]
            {
                continue;
            }
            let should_latch = match self.metrics.pending_leg_funding[idx] {
                None => true,
                Some((prior_ms, _, _)) => sample.next_settlement_ms <= prior_ms,
            };
            if should_latch {
                self.metrics.pending_leg_funding[idx] = Some((
                    sample.next_settlement_ms,
                    sample.rate_bps_per_period,
                    sample.sampled_at_ms,
                ));
            }
        }
    }

    fn book_portfolio_funding_signed_cash(&mut self, fired: [Option<(u64, Decimal, f64)>; 2]) {
        let sync_tol = self.cfg.market_meta.funding_settlement_sync_tol_ms;
        if let (Some((ts0, inv0, c0)), Some((ts1, inv1, c1))) = (fired[0], fired[1]) {
            let sync_hedged = ts0.abs_diff(ts1) <= sync_tol
                && !inv0.is_zero()
                && !inv1.is_zero()
                && (inv0 > Decimal::ZERO) != (inv1 > Decimal::ZERO)
                && c0.is_finite()
                && c1.is_finite();
            if sync_hedged {
                let (port_c0, port_c1) = if c0 < 0.0 && c1 > 0.0 {
                    (c0, c1.min(-c0))
                } else if c1 < 0.0 && c0 > 0.0 {
                    (c0.min(-c1), c1)
                } else {
                    (c0.min(0.0), c1.min(0.0))
                };
                push_signed_event(
                    &mut self.metrics.intra_window_signed_net_cash_events_by_leg[0],
                    ts0,
                    port_c0,
                );
                push_signed_event(
                    &mut self.metrics.intra_window_signed_net_cash_events_by_leg[1],
                    ts1,
                    port_c1,
                );
                self.metrics.unpaired_funding_settlement_by_leg = [None, None];
                return;
            }
        }
        for (idx, item) in fired.iter().enumerate() {
            let Some((ts, inv, cash)) = *item else {
                continue;
            };
            if cash < 0.0 {
                push_signed_event(
                    &mut self.metrics.intra_window_signed_net_cash_events_by_leg[idx],
                    ts,
                    cash,
                );
            }
            let other = 1 - idx;
            let mut paired = false;
            if let Some((o_ts, o_inv, o_cash)) =
                self.metrics.unpaired_funding_settlement_by_leg[other]
                && ts.abs_diff(o_ts) <= sync_tol
                && !inv.is_zero()
                && !o_inv.is_zero()
                && (inv > Decimal::ZERO) != (o_inv > Decimal::ZERO)
                && cash.is_finite()
                && o_cash.is_finite()
            {
                if cash > 0.0 && o_cash < 0.0 {
                    push_signed_event(
                        &mut self.metrics.intra_window_signed_net_cash_events_by_leg[idx],
                        ts,
                        cash.min(-o_cash),
                    );
                } else if cash < 0.0
                    && o_cash > 0.0
                    && o_ts > self.metrics.last_reconciled_obs_ms[other]
                {
                    push_signed_event(
                        &mut self.metrics.intra_window_signed_net_cash_events_by_leg[other],
                        o_ts,
                        o_cash.min(-cash),
                    );
                }
                self.metrics.unpaired_funding_settlement_by_leg[other] = None;
                paired = true;
            }
            self.metrics.unpaired_funding_settlement_by_leg[idx] =
                (!paired).then_some((ts, inv, cash));
        }
    }
}
