//! Pure paired-order routing and read-only decision evidence. Route intent is distinct from a crossing of before_send and from a fill.
use super::{
    OrderTimeInForce, PairBasisConfig, PairBasisCoordinator, PairStepOutcome, SessionRegime,
    VenuePort,
};
use crate::runtime::venue_port::LegRole;
use crate::strategy::rwa_calendar::{live_rwa_session_regime_at, utc_ms_to_et_date_minute};
use chrono::Datelike;
use rust_decimal::Decimal;

#[derive(Clone, Copy)]
pub(super) struct Calendar {
    pub regime: SessionRegime,
    nominal: SessionRegime,
    source: &'static str,
}
pub(super) fn exit_calendar(
    cfg: &PairBasisConfig,
    now: u64,
    nominal: SessionRegime,
    live: bool,
) -> Calendar {
    let legacy = Calendar {
        regime: nominal,
        nominal,
        source: "nominal",
    };
    let assets = [&cfg.primary, &cfg.hedge];
    if !live
        || assets
            .iter()
            .all(|leg| leg.asset_class.eq_ignore_ascii_case("crypto"))
    {
        return legacy;
    }
    if !assets
        .iter()
        .all(|leg| leg.asset_class.eq_ignore_ascii_case("equity"))
    {
        return Calendar {
            source: "unknown",
            ..legacy
        };
    }
    if !utc_ms_to_et_date_minute(now).is_some_and(|(dt, _)| (2024..=2028).contains(&dt.year())) {
        return Calendar {
            source: "unknown",
            ..legacy
        };
    }
    Calendar {
        regime: live_rwa_session_regime_at(now),
        nominal,
        source: "nyse_2024_2028",
    }
}

fn regime_label(regime: SessionRegime) -> &'static str {
    match regime {
        SessionRegime::OffHours => "off_hours",
        SessionRegime::PreMarket => "pre_market",
        SessionRegime::UsRth => "us_rth",
        SessionRegime::PostMarket => "post_market",
    }
}

pub(super) struct Candidate {
    pub now_ms: u64,
    pub kind: &'static str,
    pub first_leg: LegRole,
    pub calendar: Calendar,
    pub eligible: bool,
    pub timed_out: bool,
    pub bypass: bool,
    pub reason: &'static str,
    pub plan: Option<&'static str>,
    pub quantity: Decimal,
    pub levels: [usize; 2],
}

#[derive(Default)]
pub(super) struct RouteTrace {
    pub live_calendar: bool,
    pub candidate: Option<Candidate>,
    start: u64,
    sent: Option<&'static str>,
    deferred: Option<(u64, u64)>,
    warned_calendar: bool,
}
impl RouteTrace {
    pub fn begin(&mut self, start: u64, live: bool) {
        self.start = start;
        self.live_calendar = live;
        self.candidate = None;
        self.sent = None;
    }
    pub fn note_submission(&mut self, tif: OrderTimeInForce) {
        self.sent.get_or_insert(match tif {
            OrderTimeInForce::Ioc => "ioc",
            OrderTimeInForce::PostOnly => "post_only",
            OrderTimeInForce::Gtc => "gtc",
        });
    }
    pub fn note_deferral(&mut self, now: u64, hold_ms: u64, pair_id: &str) {
        if let Some((_, n)) = &mut self.deferred {
            *n = n.saturating_add(1);
            return;
        }
        self.deferred = Some((now, 1));
        tracing::info!(
            pair_id,
            hold_ms,
            decision_ms = now,
            "pair_basis_exit_deferral_start"
        );
    }
    #[cfg(test)]
    pub fn deferred_checks(&self) -> Option<u64> {
        self.deferred.map(|(_, n)| n)
    }
    pub fn end_deferral(&mut self, now: u64, pair_id: &str, reason: &str) {
        if let Some((start, rechecks)) = self.deferred.take() {
            tracing::info!(
                pair_id,
                reason,
                rechecks,
                duration_ms = now.saturating_sub(start),
                decision_ms = now,
                "pair_basis_exit_deferral_end"
            );
        }
    }
}
impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Exclusive end. Failed prechecks can consume a sequence number without submitting.
    pub(crate) fn decision_range(&self) -> (u64, u16, u64, u64) {
        (
            self.metrics.ticks,
            self.journal.as_ref().map_or(1, |j| j.session_epoch()),
            self.route.start,
            self.seq_counter + 1,
        )
    }
    pub(super) fn log_route(&mut self, out: &anyhow::Result<PairStepOutcome>) {
        let Some(c) = self.route.candidate.as_ref() else {
            return;
        };
        if c.calendar.source == "unknown" && !self.route.warned_calendar {
            self.route.warned_calendar = true;
            tracing::warn!("equity route outside actual calendar coverage");
        }
        let (decision_seq, session_epoch, seq_start, seq_end) = self.decision_range();
        let outcome = match out {
            Ok(PairStepOutcome::PairedExecuted { .. }) => "executed",
            Ok(PairStepOutcome::ShadowSignal { .. }) => "shadow",
            Ok(PairStepOutcome::Hold { .. }) => "hold",
            Ok(PairStepOutcome::HaltedRisk { .. }) => "halted",
            Ok(PairStepOutcome::HaltedUncertain { .. }) => "uncertain",
            Ok(PairStepOutcome::SingleLegReduced { .. }) => "reduced",
            Err(_) => "error",
        };
        tracing::info!(pair_id=%self.cfg.pair_id,decision_seq,session_epoch,seq_start,seq_end,
            decision_ms=c.now_ms,kind=c.kind,first_leg=c.first_leg.as_str(),
            qty=%c.quantity,timed_out=c.timed_out,bypass=c.bypass,
            session_regime=if c.calendar.source=="unknown" {"unknown"} else {regime_label(c.calendar.regime)},
            nominal_regime=regime_label(c.calendar.nominal),
            calendar=c.calendar.source,eligible=c.eligible,planned_route=c.plan.unwrap_or("none"),
            actual_route=self.route.sent.unwrap_or("none"),reason=c.reason,outcome,
            first_levels=c.levels[0],second_levels=c.levels[1],
            "pair_basis_route_decision");
    }
}

use super::{leg2::ForeseeablePairArgs, metrics};
use crate::strategy::{basis_core::NormalizedLegBook, pair_basis::PairLimitContext};
pub(super) struct PairPlan<'a> {
    pub(super) first_buy: bool,
    pub(super) first_step: Decimal,
    pub(super) second_buy: bool,
    pub(super) second_px: Decimal,
    pub(super) second_step: Decimal,
    pub(super) first_book: &'a NormalizedLegBook,
    pub(super) second_book: &'a NormalizedLegBook,
    pub(super) effective_exit_bp: f64,
    pub(super) passive_eligible: bool,
    pub(super) bypass: bool,
    pub(super) reason: &'static str,
    pub(super) resolved: Option<(Decimal, Decimal, bool)>,
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_pair<'a>(
        &self,
        first_leg: LegRole,
        direction_primary_buy: bool,
        qty: Decimal,
        primary_native_limit: Decimal,
        hedge_native_limit: Decimal,
        reduce_only: bool,
        timed_out: bool,
        primary_price_scale: Decimal,
        primary_book: &'a NormalizedLegBook,
        eval_primary: &NormalizedLegBook,
        hedge_book: &'a NormalizedLegBook,
        now_ms: u64,
        regime: SessionRegime,
    ) -> PairPlan<'a> {
        let effective_exit_bp = self.effective_exit_bp(now_ms);
        let (primary_limit_px, hedge_limit_px) = self.cfg.bound_pair_limits(PairLimitContext {
            first_leg,
            direction_primary_buy,
            reduce_only,
            timed_out,
            effective_exit_bp,
            eval_primary,
            hedge_book,
            primary_price_scale,
            primary_native_limit,
            hedge_native_limit,
        });
        let (
            first_buy,
            first_px,
            first_step,
            second_buy,
            second_px,
            second_step,
            first_book,
            second_book,
        ) = match first_leg {
            LegRole::Primary => (
                direction_primary_buy,
                primary_limit_px,
                self.cfg.primary.step_size,
                !direction_primary_buy,
                hedge_limit_px,
                self.cfg.hedge.step_size,
                primary_book,
                hedge_book,
            ),
            LegRole::Hedge => (
                !direction_primary_buy,
                hedge_limit_px,
                self.cfg.hedge.step_size,
                direction_primary_buy,
                primary_limit_px,
                self.cfg.primary.step_size,
                hedge_book,
                primary_book,
            ),
        };
        let passive_eligible =
            metrics::is_passive_leg1_exit_eligible(&self.cfg, reduce_only, timed_out, regime);
        let use_passive_first_leg = metrics::should_use_passive_leg1_exit(
            &self.cfg,
            metrics::PassiveExitEval {
                first_leg,
                first_buy,
                reduce_only,
                timed_out,
                qty,
                primary_book,
                hedge_book,
                primary_limit_px,
                hedge_limit_px,
                primary_price_scale,
            },
            regime,
        );
        let eval_primary_limit = primary_native_limit * primary_price_scale;
        let mk_args = |wire_px: Decimal| ForeseeablePairArgs {
            first_leg,
            first_buy,
            second_buy,
            qty,
            first_wire_px: wire_px,
            second_px,
            first_book,
            second_book,
            reduce_only,
            primary_price_scale,
        };
        let try_resolve = |wire_px: Decimal| {
            self.resolve_feasible_pair_qty(
                mk_args(wire_px),
                direction_primary_buy,
                eval_primary,
                hedge_book,
                eval_primary_limit,
                hedge_native_limit,
            )
        };
        let passive_px = use_passive_first_leg
            .then(|| {
                self.passive_leg1_wire_price(
                    first_leg,
                    first_buy,
                    first_book,
                    second_book,
                    primary_price_scale,
                    effective_exit_bp,
                )
            })
            .flatten();
        let ioc_px = self.quantize_leg_limit_price(first_leg, first_px, first_buy);
        // Precedence: (1) full `qty` passive, (2) full `qty` IOC, (3) stepped-down passive,
        // (4) stepped-down IOC. Preserves full-size IOC fallback when passive breaches cap/min,
        // while still stepping down on `shared_step` before holding on hard time-stop exits.
        let resolved = if let Some(px) = passive_px
            && self.foreseeable_pair_legs_feasible(mk_args(px))
        {
            Some((qty, px, true))
        } else if let Some(px) = ioc_px
            && self.foreseeable_pair_legs_feasible(mk_args(px))
        {
            Some((qty, px, false))
        } else if let Some(px) = passive_px
            && let Some(q) = try_resolve(px)
        {
            Some((q, px, true))
        } else if let Some(px) = ioc_px
            && let Some(q) = try_resolve(px)
        {
            Some((q, px, false))
        } else {
            None
        };
        let reason = if resolved.is_none() {
            "infeasible"
        } else if !reduce_only {
            "entry"
        } else if timed_out {
            "timeout"
        } else if self.cfg.passive_exit_wait_ms == 0 {
            "passive_disabled"
        } else if !passive_eligible {
            "rth_disabled"
        } else if !use_passive_first_leg {
            "crossing_edge"
        } else if resolved.is_some_and(|(_, _, passive)| !passive) {
            "passive_infeasible"
        } else {
            "passive"
        };
        PairPlan {
            first_buy,
            first_step,
            second_buy,
            second_px,
            second_step,
            first_book,
            second_book,
            effective_exit_bp,
            passive_eligible,
            bypass: passive_eligible && !use_passive_first_leg,
            reason,
            resolved,
        }
    }
}
