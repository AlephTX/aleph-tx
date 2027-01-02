//! Cash estimates for reported paired executions only. A positive fill needs
//! its own VWAP. Neither the order limit nor a quote stands in for a fill.
#[path = "pair_basis_cash_state.rs"]
pub(super) mod cash_state;
#[path = "pair_basis_venue_loss.rs"]
mod venue_loss;

use super::{PairBasisCoordinator, metrics};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::{
    FxQuote, FxScaleTriple, PairBasisConfig, PairCycleCash, PairStepOutcome,
    protective_unwind_price,
};
use aleph_domain::Clock;
use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

/// Effective equity after deducting intra-window conservative unpriced loss reserves.
/// Returns `f64::NAN` on non-finite inputs so [`DailyLossGuard::would_breach`] fails closed.
pub(crate) fn effective_equity_after_reserve(equity_usd: f64, reserve_usd: f64) -> f64 {
    if !equity_usd.is_finite() || !reserve_usd.is_finite() {
        return f64::NAN;
    }
    (equity_usd - reserve_usd.max(0.0)).max(0.0)
}

#[derive(Clone, Copy, Default)]
pub(super) struct CycleFallbackPrices {
    pub first: Option<Decimal>,
    pub second: Option<Decimal>,
    pub unwind: Option<Decimal>,
}

#[derive(Clone, Copy)]
pub(super) struct CycleFills {
    pub first_leg: LegRole,
    pub first_buy: bool,
    pub passive: bool,
    pub first: (Decimal, Option<Decimal>),
    // On exit this already includes the recovery fill and its weighted price.
    pub second: (Decimal, Option<Decimal>),
    pub entry_unwound: Decimal,
    pub unwind_avg_px: Option<Decimal>,
}

pub(super) struct SingleReduceFx<'a, 'b> {
    pub(super) primary_price_scale: Decimal,
    pub(super) decision_fx: Option<FxQuote>,
    pub(super) sample: Option<&'a mut super::entry::Sample<'b>>,
}

pub(super) struct CycleReport {
    pub kind: &'static str,
    pub exec_ms: u64,
    pub residual: Decimal,
    pub orphan_unwound: Decimal,
}

struct CycleEstimate {
    cash: PairCycleCash,
    priced_fees_usd: f64,
    pair_fee_bps: f64,
}

fn notional((qty, px): (Decimal, Option<Decimal>), fx: Option<Decimal>) -> Option<Decimal> {
    if qty.is_zero() {
        return Some(Decimal::ZERO);
    }
    if qty < Decimal::ZERO || px? <= Decimal::ZERO {
        return None;
    }
    qty.checked_mul(px?)?.checked_mul(fx?)
}

fn fee(value: Option<Decimal>, bp: f64) -> Option<Decimal> {
    value?
        .checked_mul(Decimal::from_f64(bp)?)?
        .checked_div(Decimal::from(10_000))
}

// Use the two USD rates observed at decision time. The price ratio alone
// cancels common-mode depeg and cannot value a USD cash flow.
fn estimate_cycle(
    cfg: &PairBasisConfig,
    fills: CycleFills,
    requires_peg: bool,
    decision_fx: Option<FxQuote>,
) -> CycleEstimate {
    let rates = if requires_peg {
        decision_fx.and_then(|fx| {
            let p = Decimal::from_f64(fx.primary_usd)?;
            let h = Decimal::from_f64(fx.hedge_usd)?;
            (p > Decimal::ZERO && h > Decimal::ZERO).then_some((p, h))
        })
    } else {
        Some((Decimal::ONE, Decimal::ONE))
    };
    let fx_basis = match (requires_peg, rates) {
        (false, _) => "same_settlement_at_par",
        (true, Some(_)) => "decision_quote",
        (true, None) => "missing",
    };
    let (p, h) = rates.unzip();
    let (first, second, fx1, fx2) = match fills.first_leg {
        LegRole::Primary => (&cfg.primary, &cfg.hedge, p, h),
        LegRole::Hedge => (&cfg.hedge, &cfg.primary, h, p),
    };
    let first_bp = if fills.passive {
        first.maker_fee_bps
    } else {
        first.taker_fee_bps
    };
    let n1 = notional(fills.first, fx1);
    let n2 = notional(fills.second, fx2);
    let nu = notional((fills.entry_unwound, fills.unwind_avg_px), fx1);
    let fees = [
        fee(n1, first_bp),
        fee(n2, second.taker_fee_bps),
        fee(nu, first.taker_fee_bps),
    ];
    let subtotal = fees
        .iter()
        .flatten()
        .try_fold(Decimal::ZERO, |a, b| a.checked_add(*b));
    let est_fee_usd = subtotal.filter(|_| fees.iter().all(Option::is_some));
    let sign = |sale: Decimal| if fills.first_buy { -sale } else { sale };
    let trade_cash_usd = n1
        .and_then(|n| n.checked_sub(n2?)?.checked_sub(nu?))
        .map(sign);
    let entry_unwind_round_trip_usd = if fills.entry_unwound > Decimal::ZERO {
        notional((fills.entry_unwound, fills.first.1), fx1)
            .and_then(|cost| cost.checked_sub(nu?))
            .map(sign)
    } else {
        None
    };
    let gross_notional_usd = n1
        .and_then(|v1| v1.checked_add(n2?)?.checked_add(nu?))
        .filter(|v| *v >= Decimal::ZERO);
    let primary_is_buy = (fills.first_leg == LegRole::Primary) == fills.first_buy;
    CycleEstimate {
        cash: PairCycleCash {
            fx_basis,
            primary_is_buy,
            unwind_avg_px: fills.unwind_avg_px,
            trade_cash_usd,
            est_fee_usd,
            est_net_cash_usd: trade_cash_usd.and_then(|cash| cash.checked_sub(est_fee_usd?)),
            gross_notional_usd,
            entry_unwind_round_trip_usd,
        },
        priced_fees_usd: subtotal.and_then(|v| v.to_f64()).unwrap_or_default(),
        pair_fee_bps: first_bp + second.taker_fee_bps,
    }
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Checked conversion of an FX-scaled Primary evaluation limit back into Primary's native
    /// quote currency. On overflow or non-positive scale/result:
    /// - `mandatory == true` (Priority 0 single-leg reductions & `timed_out` exits) falls back
    ///   safely to native [`protective_unwind_price`] at `1:1` parity scale without panicking.
    /// - `mandatory == false` (entries & voluntary exits) fails closed (`None`).
    pub(super) fn unscale_primary_limit_checked(
        &self,
        raw_primary: &NormalizedLegBook,
        is_buy: bool,
        eval_limit_px: Decimal,
        scale: Decimal,
        mandatory: bool,
    ) -> Option<(Decimal, Decimal)> {
        if scale > Decimal::ZERO
            && let Some(native) = eval_limit_px.checked_div(scale)
            && native > Decimal::ZERO
        {
            return Some((native, scale));
        }
        if !mandatory {
            return None;
        }
        let fallback = protective_unwind_price(raw_primary, is_buy, self.cfg.slippage_bps)
            .ok()
            .filter(|px| *px > Decimal::ZERO)
            .or_else(|| {
                let touch = if is_buy {
                    raw_primary.ask_px
                } else {
                    raw_primary.bid_px
                };
                (touch > Decimal::ZERO).then_some(touch)
            })?;
        Some((fallback, Decimal::ONE))
    }

    /// Conservative worst-case fee + slippage (+ cross-stablecoin peg uncertainty) USD reserve
    /// for a single positive fill whose true cash/fee could not be priced (`avg_px` or FX missing).
    fn conservative_unpriced_leg_reserve_usd(
        &self,
        qty: Decimal,
        avg_px: Option<Decimal>,
        fallback_px: Option<Decimal>,
        taker_fee_bps: f64,
    ) -> f64 {
        if qty <= Decimal::ZERO {
            return 0.0;
        }
        let ref_px = avg_px
            .filter(|p| *p > Decimal::ZERO)
            .or_else(|| fallback_px.filter(|p| *p > Decimal::ZERO));
        let base_notional = match (qty.to_f64(), ref_px.and_then(|p| p.to_f64())) {
            (Some(q), Some(p)) if q.is_finite() && p.is_finite() && q > 0.0 && p > 0.0 => {
                let n = q * p;
                if n.is_finite() && n > 0.0 {
                    n
                } else {
                    f64::INFINITY
                }
            }
            _ => {
                let fb = self
                    .cfg
                    .max_notional_usd
                    .max(self.cfg.max_order_usd)
                    .max(self.cfg.clip_usd);
                if fb.is_finite() && fb > 0.0 {
                    fb
                } else {
                    f64::INFINITY
                }
            }
        };
        let requires_peg = self.audit.requires_cross_stablecoin_peg;
        if !taker_fee_bps.is_finite()
            || !self.cfg.orphan_unwind_slippage_bps.is_finite()
            || !self.cfg.slippage_bps.is_finite()
            || (requires_peg && !self.cfg.cross_stablecoin_max_depeg_bps.is_finite())
        {
            return f64::INFINITY;
        }
        let fx_upper = if requires_peg {
            1.0 + super::super::fx::MAX_TRUSTED_STABLECOIN_DEPEG_BPS / 10_000.0
        } else {
            1.0
        };
        let slip_bps = self
            .cfg
            .orphan_unwind_slippage_bps
            .max(self.cfg.slippage_bps)
            .max(super::MIN_FLATTEN_SLIPPAGE_BPS);
        let depeg_bps = if requires_peg {
            self.cfg.cross_stablecoin_max_depeg_bps.max(0.0)
        } else {
            0.0
        };
        let worst_bps = taker_fee_bps.max(0.0) + slip_bps + depeg_bps;
        let res = base_notional * fx_upper * (worst_bps / 10_000.0);
        if res.is_finite() && res > 0.0 {
            res
        } else {
            f64::INFINITY
        }
    }

    fn book_unpriced_loss_reserve(&mut self, reserve_usd: f64, done_ms: u64) {
        if reserve_usd == 0.0 {
            return;
        }
        self.metrics.last_unpriced_reserve_ms = self.metrics.last_unpriced_reserve_ms.max(done_ms);
        if reserve_usd.is_finite() && reserve_usd > 0.0 {
            self.metrics.unpriced_loss_reserve_usd += reserve_usd;
            self.metrics.intra_window_unpriced_reserve_usd += reserve_usd;
        } else {
            self.metrics.unpriced_loss_reserve_usd = f64::INFINITY;
            self.metrics.intra_window_unpriced_reserve_usd = f64::INFINITY;
        }
    }

    pub(crate) fn last_unpriced_reserve_ms(&self) -> u64 {
        self.metrics.last_unpriced_reserve_ms
    }

    #[cfg(test)]
    pub(crate) fn seed_unpriced_reserve_for_test(&mut self, reserve_usd: f64, done_ms: u64) {
        self.note_new_day_unpriced_booking(done_ms);
        self.book_unpriced_loss_reserve(reserve_usd, done_ms);
        self.book_scalar_unpriced_reserve_both_legs(reserve_usd, done_ms);
        self.persist_cash_guard(utc_day_from_ms(done_ms));
    }

    #[cfg(test)]
    pub(crate) fn set_pending_position_confirmation_for_test(&mut self, pending: bool) {
        self.pending_position_confirmation = pending;
    }

    pub(crate) fn incomplete_cash_entry_blocked(&self) -> bool {
        self.cfg.max_incomplete_cash_cycles > 0
            && self.metrics.incomplete_cash_cycles >= self.cfg.max_incomplete_cash_cycles
    }

    pub(crate) fn entry_cooldown_active(&self, now_ms: u64) -> bool {
        now_ms < self.entry_cooldown_until_ms
    }

    pub(crate) fn intra_window_unpriced_reserve_usd(&self) -> f64 {
        self.metrics.intra_window_unpriced_reserve_usd
    }

    /// Estimate one-side USD notional for a dry-run `ShadowSignal` quantity using the
    /// latest trusted hedge mid price, falling back to `cfg.clip_usd` if unavailable.
    pub(crate) fn estimate_shadow_signal_notional_usd(&self, qty: Option<Decimal>) -> f64 {
        let clip = self.cfg.clip_usd;
        let mid = self.book_order.last_mid.mid_px;
        qty.filter(|q| *q > Decimal::ZERO)
            .and_then(|q| q.to_f64())
            .filter(|q| q.is_finite() && *q > 0.0 && mid.is_finite() && mid > 0.0)
            .map(|q| q * mid)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or_else(|| {
                if clip.is_finite() && clip > 0.0 {
                    clip
                } else {
                    0.0
                }
            })
    }

    pub(super) fn resolve_entry_block_reason(
        &mut self,
        now_ms: u64,
        fx_block_reason: Option<&'static str>,
        has_funding_clock: bool,
        external_daily_loss: Option<&DailyLossGuard>,
    ) -> Option<&'static str> {
        self.roll_cash_guard_if_new_day(now_ms);
        if self.has_pending_position_confirmation() {
            return Some("pending_position_confirmation");
        }
        let missing_funding = (self.cfg.market_meta.require_fresh_funding_for_entry
            && self.cfg.market_meta.funding_settlement.enabled
            && !has_funding_clock)
            .then_some("funding_sample_missing_or_stale");
        fx_block_reason
            .or(missing_funding)
            .or_else(|| self.incomplete_cash_or_reserve_entry_block(now_ms, external_daily_loss))
    }

    /// Entry-only fail-closed latch checking BOTH the persistent `max_incomplete_cash_cycles`
    /// threshold and the intra-window conservative unpriced loss reserve against `DailyLossGuard`.
    /// Exits and Priority-0 single-leg reductions never consult this gate and stay 100% exempt.
    pub(crate) fn incomplete_cash_or_reserve_entry_block(
        &self,
        now_ms: u64,
        external_daily_loss: Option<&DailyLossGuard>,
    ) -> Option<&'static str> {
        let today = utc_day_from_ms(now_ms);
        if self
            .cash_guard
            .as_ref()
            .is_some_and(|g| g.is_blocked_at(today))
        {
            return Some("cash_guard_persist_failed");
        }
        let rolled_day = self
            .cash_guard
            .as_ref()
            .is_some_and(|g| today > g.utc_day());
        if !rolled_day && self.incomplete_cash_entry_blocked() {
            return Some("incomplete_cash_cycles_limit");
        }
        let reserve = self.metrics.intra_window_unpriced_reserve_usd;
        if !self.portfolio_managed_daily_loss {
            let guard = external_daily_loss.unwrap_or(&self.daily_loss);
            if reserve > 0.0 || !reserve.is_finite() {
                let eff_eq = effective_equity_after_reserve(
                    self.metrics.last_reconciled_equity_usd,
                    reserve,
                );
                if guard.would_breach(eff_eq, today) {
                    return Some("daily_loss_unpriced_reserve_breach");
                }
            }
            let realized_loss = self.unreconciled_slot_realized_loss_usd(
                self.metrics.last_reconciled_obs_ms[0],
                self.metrics.last_reconciled_obs_ms[1],
            );
            if realized_loss > 0.0 || !realized_loss.is_finite() {
                let eff_eq = effective_equity_after_reserve(
                    self.metrics.last_reconciled_equity_usd,
                    reserve + realized_loss,
                );
                if guard.would_breach(eff_eq, today) {
                    return Some("daily_loss_intra_window_breach");
                }
            }
        }
        None
    }

    /// Revalidate live cross-stablecoin FX at final `done_ms` after a Priority 0
    /// [`PairStepOutcome::SingleLegReduced`] fill/backfill, maintaining accounting parity with
    /// [`Self::report_paired_cash`] (`total_est_fees_usd` / `incomplete_cash_cycles`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_single_reduce_settlement_fx(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        filled: Decimal,
        avg_px: Option<Decimal>,
        fallback_px: Decimal,
        decision_fx: Option<FxQuote>,
        done_ms: u64,
        live_fx_sample: Option<&mut super::entry::Sample<'_>>,
    ) {
        if filled <= Decimal::ZERO {
            return;
        }
        let requires_peg = self.audit.requires_cross_stablecoin_peg;
        let (fx_usd, fx_basis) = if requires_peg {
            let (_, settlement_fx) = self.resolve_settlement_fx_at(
                leg,
                is_buy,
                Decimal::ONE,
                decision_fx,
                done_ms,
                live_fx_sample,
            );
            let usd = settlement_fx.and_then(|fx| {
                let raw = match leg {
                    LegRole::Primary => fx.primary_usd,
                    LegRole::Hedge => fx.hedge_usd,
                };
                Decimal::from_f64(raw).filter(|d| *d > Decimal::ZERO)
            });
            let basis = if usd.is_some() {
                "decision_quote"
            } else {
                "missing"
            };
            (usd, basis)
        } else {
            (Some(Decimal::ONE), "same_settlement_at_par")
        };
        let taker_bp = match leg {
            LegRole::Primary => self.cfg.primary.taker_fee_bps,
            LegRole::Hedge => self.cfg.hedge.taker_fee_bps,
        };
        let est_fee = fee(notional((filled, avg_px), fx_usd), taker_bp);
        if let Some(fee_usd) = est_fee.and_then(|v| v.to_f64()).filter(|v| v.is_finite()) {
            self.metrics.total_est_fees_usd += fee_usd;
            self.record_priced_leg_fill_loss(
                leg, is_buy, filled, avg_px, fx_usd, taker_bp, done_ms, false,
            );
        } else {
            self.note_new_day_unpriced_booking(done_ms);
            self.metrics.incomplete_cash_cycles += 1;
            let reserve = self.conservative_unpriced_leg_reserve_usd(
                filled,
                avg_px,
                Some(fallback_px),
                taker_bp,
            );
            self.book_leg_unpriced_loss_reserve(leg, reserve, done_ms);
            self.persist_cash_guard(utc_day_from_ms(done_ms));
        }
        tracing::debug!(
            pair_id = %self.cfg.pair_id,
            leg = leg.as_str(),
            fx_basis,
            filled = %filled,
            est_fee_usd = ?est_fee,
            "pair_basis_single_reduce_settlement"
        );
    }

    /// Read-only pre-dispatch Leg-2 entry guard check (RTH open blackout, mid-jump velocity, and
    /// Leg-2 staleness) matching `pair_basis_route::plan_pair_dispatch` for portfolio ranking parity.
    pub(crate) fn leg2_guard_entry_block_reason(
        &self,
        now_ms: u64,
        second_book: &NormalizedLegBook,
    ) -> Option<&'static str> {
        let guard = self.cfg.leg2_liquidity_guard;
        if !guard.enabled {
            return None;
        }
        let is_equity_pair = self.cfg.primary.asset_class.eq_ignore_ascii_case("equity")
            || self.cfg.hedge.asset_class.eq_ignore_ascii_case("equity");
        if is_equity_pair
            && super::super::leg2_guard::is_in_rth_open_blackout(now_ms, guard.rth_open_blackout_ms)
        {
            return Some("rth_open_blackout");
        }
        if self.leg2_jump_tracker.exceeds_bps(
            now_ms,
            guard.jump_window_ms,
            guard.max_leg2_abs_move_bps,
        ) {
            return Some("leg2_jump_velocity");
        }
        super::super::leg2_guard::leg2_entry_staleness_block(
            &guard,
            now_ms,
            second_book.receipt_ms,
            second_book.source_ms,
            self.cfg.max_venue_clock_skew_ms,
        )
    }

    pub(super) fn single_reduce_fx_scale(
        &self,
        leg: LegRole,
        fx: &SingleReduceFx<'_, '_>,
    ) -> Decimal {
        if leg == LegRole::Primary
            && self.audit.requires_cross_stablecoin_peg
            && fx.primary_price_scale > Decimal::ZERO
        {
            fx.primary_price_scale
        } else {
            Decimal::ONE
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_emergency_reduce_action(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        fx_scales: FxScaleTriple,
        fx_quote: Option<FxQuote>,
        fx_untrusted: bool,
        raw_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        admission: metrics::BookAdmission,
        now_ms: u64,
        clock: &impl Clock,
        sample: &mut super::entry::Sample<'_>,
    ) -> Result<PairStepOutcome> {
        let (native_px, eff_s, traded_book, traded_order, other_rx) = match leg {
            LegRole::Primary => {
                let other_rx = (admission.hedge_order != metrics::LegQuoteOrder::InvalidBook)
                    .then_some(hedge_book.receipt_ms);
                let s = fx_scales.for_primary_side(is_buy);
                let Some((px, eff)) =
                    self.unscale_primary_limit_checked(raw_primary, is_buy, limit_price, s, true)
                else {
                    self.core.clear_undispatched_in_flight();
                    return Ok(PairStepOutcome::Hold {
                        reason: "invalid_primary_fx_unscale".to_owned(),
                    });
                };
                (px, eff, raw_primary, admission.primary_order, other_rx)
            }
            LegRole::Hedge => {
                let other_rx = (admission.primary_order != metrics::LegQuoteOrder::InvalidBook)
                    .then_some(raw_primary.receipt_ms);
                (
                    limit_price,
                    Decimal::ONE,
                    hedge_book,
                    admission.hedge_order,
                    other_rx,
                )
            }
        };
        let fx = SingleReduceFx {
            primary_price_scale: eff_s,
            decision_fx: fx_quote.filter(|_| !fx_untrusted),
            sample: Some(sample),
        };
        self.execute_single_reduce(
            leg,
            is_buy,
            qty,
            native_px,
            fx,
            traded_book,
            traded_order,
            other_rx,
            now_ms,
            clock,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn should_defer_timeout_exit(
        &mut self,
        direction_primary_buy: bool,
        qty: Decimal,
        native_p_lim: Decimal,
        hedge_limit_px: Decimal,
        eval_scale: Decimal,
        timed_out: bool,
        raw_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        now_ms: u64,
    ) -> bool {
        let hold_ms = self
            .core
            .entry_open_ms()
            .map_or(0, |open_ms| now_ms.saturating_sub(open_ms));
        let hard_timeout_cap_ms = self.cfg.effective_max_hold_ms().saturating_mul(2);
        if !(timed_out
            && !self.core.is_emergency_adl_delta_breach()
            && hold_ms < hard_timeout_cap_ms)
        {
            return false;
        }
        let Some(min_timeout_edge_bp) = self.cfg.timeout_exit_min_edge_bp else {
            return false;
        };
        let first_leg = self.resolved_first_leg();
        let first_buy = match first_leg {
            LegRole::Primary => direction_primary_buy,
            LegRole::Hedge => !direction_primary_buy,
        };
        let l2_edge_bp = metrics::l2_crossing_exit_edge_bps(metrics::PassiveExitEval {
            first_leg,
            first_buy,
            reduce_only: true,
            timed_out: true,
            qty,
            primary_book: raw_primary,
            hedge_book,
            primary_limit_px: native_p_lim,
            hedge_limit_px,
            primary_price_scale: eval_scale,
        });
        if l2_edge_bp.is_none_or(|edge| edge < min_timeout_edge_bp) {
            self.clear_in_flight_no_fill(now_ms);
            self.metrics.timeout_exit_deferrals += 1;
            self.route.note_deferral(now_ms, hold_ms, &self.cfg.pair_id);
            return true;
        }
        false
    }

    /// Revalidate cross-stablecoin FX at final cycle completion (`done_ms`) after any multi-slice
    /// Leg-2 retries, orphan unwinds, or VWAP backfill. Refreshes from `live_fx_sample` when
    /// available and degrades stale, missing, future-skewed, or corrupt (`> 5_000 bp`) quotes
    /// cleanly to `(Decimal::ONE, None)` so `PairCycleCash` emits `fx_basis = "missing"`.
    pub(super) fn resolve_settlement_fx_at(
        &self,
        first_leg: LegRole,
        first_buy: bool,
        primary_price_scale: Decimal,
        decision_fx: Option<FxQuote>,
        done_ms: u64,
        live_fx_sample: Option<&mut super::entry::Sample<'_>>,
    ) -> (Decimal, Option<FxQuote>) {
        if !self.audit.requires_cross_stablecoin_peg {
            return (primary_price_scale, decision_fx);
        }
        let primary_is_buy = (first_leg == LegRole::Primary) == first_buy;
        let (candidate_fx, fx_now) = if let Some(sample_fn) = live_fx_sample {
            let live = sample_fn(&self.audit);
            (live.fx, live.now_ms.max(done_ms))
        } else {
            (decision_fx, done_ms)
        };
        match self.cfg.resolve_fx(true, candidate_fx, fx_now) {
            Ok(resolved) if !resolved.parity_fallback => {
                (resolved.for_primary_side(primary_is_buy), candidate_fx)
            }
            _ => (Decimal::ONE, None),
        }
    }

    /// Report execution economics after inventory has already been updated.
    pub(super) fn report_paired_cash(
        &mut self,
        fills: CycleFills,
        fallback_px: CycleFallbackPrices,
        report: CycleReport,
        primary_price_scale: Decimal,
        decision_fx: Option<FxQuote>,
        done_ms: u64,
    ) -> PairStepOutcome {
        let requires_peg = self.audit.requires_cross_stablecoin_peg;
        let primary_is_buy = (fills.first_leg == LegRole::Primary) == fills.first_buy;
        let (effective_scale, effective_fx) = if requires_peg {
            match self.cfg.resolve_fx(true, decision_fx, done_ms) {
                Ok(resolved) if !resolved.parity_fallback => {
                    (resolved.for_primary_side(primary_is_buy), decision_fx)
                }
                _ => (Decimal::ONE, None),
            }
        } else {
            (primary_price_scale, decision_fx)
        };
        // A protective exit may use a 1:1 fallback that cannot value an economic spread.
        let realized_edge_bps = if fills.first.0 > fills.entry_unwound
            && fills.second.0 > Decimal::ZERO
            && (!requires_peg || effective_fx.is_some())
        {
            metrics::compute_realized_pair_edge_bps(
                fills.first_leg,
                fills.first_buy,
                fills.first.1,
                fills.second.1,
                effective_scale,
            )
        } else {
            None
        };
        let estimate = estimate_cycle(&self.cfg, fills, requires_peg, effective_fx);
        self.metrics.total_est_fees_usd += estimate.priced_fees_usd;
        self.record_paired_leg_losses(fills, requires_peg, effective_fx, done_ms);
        if estimate.cash.est_net_cash_usd.is_none() {
            self.note_new_day_unpriced_booking(done_ms);
            self.metrics.incomplete_cash_cycles += 1;
            let (first_taker, second_taker) = match fills.first_leg {
                LegRole::Primary => (self.cfg.primary.taker_fee_bps, self.cfg.hedge.taker_fee_bps),
                LegRole::Hedge => (self.cfg.hedge.taker_fee_bps, self.cfg.primary.taker_fee_bps),
            };
            let fx_missing = requires_peg && effective_fx.is_none();
            let mut by_leg = [0.0_f64; 2];
            let legs = [
                (
                    fills.first_leg,
                    fills.first.0,
                    fills.first.1,
                    fallback_px.first,
                    first_taker,
                ),
                (
                    fills.first_leg.other(),
                    fills.second.0,
                    fills.second.1,
                    fallback_px.second,
                    second_taker,
                ),
                (
                    fills.first_leg,
                    fills.entry_unwound,
                    fills.unwind_avg_px,
                    fallback_px.unwind,
                    first_taker,
                ),
            ];
            for (leg, q, px, fb, bp) in legs {
                if q > Decimal::ZERO && (fx_missing || px.is_none()) {
                    by_leg[usize::from(leg == LegRole::Hedge)] +=
                        self.conservative_unpriced_leg_reserve_usd(q, px, fb, bp);
                }
            }
            if by_leg[0] == 0.0 && by_leg[1] == 0.0 {
                for (leg, q, px, fb, bp) in legs {
                    if q > Decimal::ZERO {
                        by_leg[usize::from(leg == LegRole::Hedge)] +=
                            self.conservative_unpriced_leg_reserve_usd(q, px, fb, bp);
                    }
                }
            }
            self.book_leg_unpriced_loss_reserve(LegRole::Primary, by_leg[0], done_ms);
            self.book_leg_unpriced_loss_reserve(LegRole::Hedge, by_leg[1], done_ms);
            self.persist_cash_guard(utc_day_from_ms(done_ms));
        }
        PairStepOutcome::PairedExecuted {
            kind: report.kind,
            first_leg: fills.first_leg,
            first_leg_passive: fills.passive,
            first_filled: fills.first.0,
            second_filled: fills.second.0,
            orphan_unwound: report.orphan_unwound,
            residual: report.residual,
            first_avg_px: fills.first.1,
            second_avg_px: fills.second.1,
            realized_edge_bps,
            est_cycle_fee_bps: estimate.pair_fee_bps,
            est_fee_usd: estimate.priced_fees_usd,
            cash: Box::new(estimate.cash),
            exec_ms: report.exec_ms,
        }
    }
}

#[cfg(test)]
#[path = "pair_basis_cash_tests.rs"]
mod cash_tests;

#[cfg(test)]
#[path = "pair_basis_leg2_m12_tests.rs"]
mod m12_tests;

#[cfg(test)]
#[path = "pair_basis_m13_tests.rs"]
mod m13_tests;

#[cfg(test)]
#[path = "pair_basis_m14_tests.rs"]
mod m14_tests;
