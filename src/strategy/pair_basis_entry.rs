//! Read-only revalidation of a new pair's first order. Never re-run the strategy
//! or apply entry admission to hedges, exits, or emergency reductions.

use super::*;
use crate::strategy::basis_core::{BasisCoreConfig, NormalizedLegBook, session_regime_at};
use crate::strategy::tail_risk::PairedLeg;
use aleph_domain::{Clock, JournalNs};
use aleph_exec::journal::ExecutionJournalRecord as Record;

#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotValuation {
    pub(crate) open_notional_usd: f64,
    pub(crate) valid_window: Option<(u64, u64)>,
}

#[derive(Clone, Copy)]
pub(super) struct Inputs {
    pub now_ms: u64,
    pub regime: SessionRegime,
    pub fx: Option<FxQuote>,
}

pub(super) type Sample<'a> = dyn FnMut(&PairCapabilityAudit) -> Inputs + Send + 'a;
pub(super) type BlockCheck<'a> = dyn FnMut(u64, SlotValuation) -> Option<&'static str> + Send + 'a;

pub(in super::super) struct Guard<'a> {
    pub(super) decision: Inputs,
    pub(super) slot_valuation: SlotValuation,
    pub(super) sample: &'a mut Sample<'a>,
    pub(super) check_blocked: &'a mut BlockCheck<'a>,
    pub(super) primary: &'a NormalizedLegBook,
    pub(super) hedge: &'a NormalizedLegBook,
    pub(super) admission: metrics::BookAdmission,
}

#[derive(Debug, thiserror::Error)]
#[error("undispatched entry: {reason}")]
pub(super) struct Blocked {
    pub reason: String,
    now_ms: u64,
}

impl Guard<'_> {
    fn check(
        &mut self,
        cfg: &PairBasisConfig,
        core: &BasisCoreConfig,
        audit: &PairCapabilityAudit,
        risk_scale: f64,
        cooldown_until_ms: u64,
    ) -> Result<(), Blocked> {
        let current = (self.sample)(audit);
        let now_ms = current.now_ms;
        let deny = |reason: &str| Blocked {
            reason: reason.to_owned(),
            now_ms,
        };
        if let Some(reason) = (self.check_blocked)(now_ms, self.slot_valuation) {
            return Err(deny(reason));
        }
        if now_ms < self.decision.now_ms || current.regime != self.decision.regime {
            return Err(deny("entry_clock_or_session_changed"));
        }
        if risk_scale <= 0.0 {
            return Err(deny("daily_loss_halted"));
        }
        if now_ms < cooldown_until_ms {
            return Err(deny("orphan_unwind_cooldown"));
        }
        if let Some(reason) = core.book_problem(now_ms, self.primary, self.hedge) {
            return Err(deny(reason));
        }
        let primary_eff_rx = self.admission.primary_effective_receipt_ms.unwrap_or(0);
        let hedge_eff_rx = self.admission.hedge_effective_receipt_ms.unwrap_or(0);
        for (eff_receipt_ms, max_age_ms, reason) in [
            (
                primary_eff_rx,
                core.max_primary_book_age_ms,
                "stale_primary_book",
            ),
            (hedge_eff_rx, core.max_hedge_book_age_ms, "stale_hedge_book"),
        ] {
            if eff_receipt_ms == 0
                || eff_receipt_ms > now_ms
                || now_ms.saturating_sub(eff_receipt_ms) > max_age_ms
            {
                return Err(deny(reason));
            }
        }
        if !self
            .admission
            .hedge_valuation_valid_window
            .is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi)
        {
            return Err(deny("stale_hedge_valuation"));
        }
        let limits = &cfg.toxicity_guard;
        if limits.enabled {
            for (limit, eff_receipt_ms, reason) in [
                (
                    limits.max_entry_primary_age_ms,
                    primary_eff_rx,
                    "toxicity_stale_entry_primary",
                ),
                (
                    limits.max_entry_hedge_age_ms,
                    hedge_eff_rx,
                    "toxicity_stale_entry_hedge",
                ),
            ] {
                if limit > 0 && now_ms.saturating_sub(eff_receipt_ms) > limit {
                    return Err(deny(reason));
                }
            }
        }
        if audit.requires_cross_stablecoin_peg {
            if current.fx != self.decision.fx {
                return Err(deny("entry_fx_changed"));
            }
            if let Some(reason) = cfg
                .resolve_fx_scale(true, current.fx, now_ms)
                .map_err(|_| deny("invalid_cross_stablecoin_fx"))?
                .1
            {
                return Err(deny(&reason));
            }
        }
        Ok(())
    }
}

pub(super) enum BookFetchOutcome {
    Both(NormalizedLegBook, NormalizedLegBook),
    Early(PairStepOutcome),
}

pub(super) struct ReadyPrimaryBook {
    pub(super) scale: Decimal,
    pub(super) fx_entry_blocked_reason: Option<String>,
    pub(super) eval_primary: NormalizedLegBook,
    pub(super) corrupt_fx_fallback: bool,
}

pub(super) enum ResolvedPrimaryBook {
    Ready(ReadyPrimaryBook),
    Early(PairStepOutcome),
}

/// Await an open-leg book fetch strictly within the remaining ADL SLA budget.
/// `biased;` always polls `fut` before the timer so immediately-ready local/SHM/sim books
/// succeed deterministically even at the exact `remaining_sla_ms == 0` boundary.
async fn fetch_within_sla<F, T>(fut: F, timeout_ms: u64) -> std::result::Result<T, ()>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(fut);
    tokio::select! {
        biased;
        res = &mut fut => Ok(res),
        _ = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)) => Err(()),
    }
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Identify an authoritatively confirmed single-leg unplanned residual (strict reduce-only
    /// policy, no in-flight order, opposite leg flat, and NOT awaiting read-2 confirmation).
    fn confirmed_single_leg_residual_role(&self) -> Option<LegRole> {
        if self.pending_position_confirmation
            || self.confirmed_unplanned_residual_since_ms().is_none()
        {
            return None;
        }
        if self.core.has_single_leg_residual_on(PairedLeg::Primary) {
            Some(LegRole::Primary)
        } else if self.core.has_single_leg_residual_on(PairedLeg::Hedge) {
            Some(LegRole::Hedge)
        } else {
            None
        }
    }

    async fn rescue_single_leg_primary(
        &mut self,
        raw_primary: NormalizedLegBook,
        decision_now: &impl Fn() -> u64,
        sample: &mut (impl FnMut(&PairCapabilityAudit) -> Inputs + Send),
        fallback_reason: Option<String>,
    ) -> Result<BookFetchOutcome> {
        self.core.reset_persist();
        let decision = sample(&self.audit);
        let now_ms = decision.now_ms;
        if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
            self.core.check_unplanned_residual_adl_halt(now_ms)
        {
            self.halted = true;
            return Ok(BookFetchOutcome::Early(PairStepOutcome::HaltedRisk {
                reason,
            }));
        }
        let p_order = metrics::record_primary_quote(
            self.core.config(),
            now_ms,
            &raw_primary,
            &mut self.book_order.primary_quote,
        );
        let (primary_price_scale, eval_primary) = match self.cfg.resolve_fx_scale(
            self.audit.requires_cross_stablecoin_peg,
            decision.fx,
            now_ms,
        ) {
            Ok((scale, _)) if scale != Decimal::ONE => {
                match scale_book_prices(&raw_primary, scale) {
                    Ok(scaled) => (scale, scaled),
                    Err(_) => (Decimal::ONE, raw_primary.clone()),
                }
            }
            Ok((scale, _)) => (scale, raw_primary.clone()),
            Err(_) => (Decimal::ONE, raw_primary.clone()),
        };
        if let Some(action) =
            self.core
                .on_single_leg_residual_book(now_ms, PairedLeg::Primary, &eval_primary)
        {
            return Ok(BookFetchOutcome::Early(match action {
                BasisCoreAction::HaltAndFlatten { reason, .. } => {
                    self.halted = true;
                    PairStepOutcome::HaltedRisk { reason }
                }
                BasisCoreAction::EmergencyReducePrimary {
                    is_buy,
                    qty,
                    limit_price,
                    ..
                } => {
                    self.execute_single_reduce(
                        LegRole::Primary,
                        is_buy,
                        qty,
                        limit_price / primary_price_scale,
                        primary_price_scale,
                        &raw_primary,
                        p_order,
                        None,
                        now_ms,
                        decision_now,
                    )
                    .await?
                }
                BasisCoreAction::Hold { reason } => PairStepOutcome::Hold {
                    reason: reason.to_owned(),
                },
                _ => PairStepOutcome::Hold {
                    reason: fallback_reason
                        .unwrap_or_else(|| "residual_recovery_blocked".to_owned()),
                },
            }));
        }
        let reason = self
            .core
            .config()
            .primary_book_problem(now_ms, &eval_primary)
            .map(str::to_owned)
            .or(fallback_reason)
            .unwrap_or_else(|| "residual_recovery_blocked".to_owned());
        Ok(BookFetchOutcome::Early(PairStepOutcome::Hold { reason }))
    }

    async fn rescue_single_leg_hedge(
        &mut self,
        hedge_book: NormalizedLegBook,
        decision_now: &impl Fn() -> u64,
        fallback_reason: Option<String>,
    ) -> Result<BookFetchOutcome> {
        self.core.reset_persist();
        let h_now = decision_now();
        let (h_order, maybe_hm) = metrics::record_surviving_hedge_quote(
            self.core.config(),
            h_now,
            &hedge_book,
            &mut self.book_order,
        );
        if let Some(hm) = maybe_hm {
            self.core.record_hedge_mid_sample(h_now, hm);
        }
        if let Some(action) =
            self.core
                .on_single_leg_residual_book(h_now, PairedLeg::Hedge, &hedge_book)
        {
            return Ok(BookFetchOutcome::Early(match action {
                BasisCoreAction::HaltAndFlatten { reason, .. } => {
                    self.halted = true;
                    PairStepOutcome::HaltedRisk { reason }
                }
                BasisCoreAction::EmergencyReduceHedge {
                    is_buy,
                    qty,
                    limit_price,
                    ..
                } => {
                    self.execute_single_reduce(
                        LegRole::Hedge,
                        is_buy,
                        qty,
                        limit_price,
                        Decimal::ONE,
                        &hedge_book,
                        h_order,
                        None,
                        h_now,
                        decision_now,
                    )
                    .await?
                }
                BasisCoreAction::Hold { reason } => PairStepOutcome::Hold {
                    reason: reason.to_owned(),
                },
                _ => PairStepOutcome::Hold {
                    reason: fallback_reason
                        .unwrap_or_else(|| "residual_recovery_blocked".to_owned()),
                },
            }));
        }
        let reason = self
            .core
            .config()
            .hedge_book_problem(h_now, &hedge_book)
            .map(str::to_owned)
            .or(fallback_reason)
            .unwrap_or_else(|| "residual_recovery_blocked".to_owned());
        Ok(BookFetchOutcome::Early(PairStepOutcome::Hold { reason }))
    }

    /// Resolve post-fetch FX scaling and scaled Primary book for `BookFetchOutcome::Both` while
    /// enforcing the 200 ms ADL SLA halt latch BEFORE FX/scaling and degrading corrupt/overflowing
    /// FX to `1:1` (with new entries blocked) whenever an unplanned residual is active.
    pub(super) fn resolve_eval_primary_with_residual_guard(
        &mut self,
        now_ms: u64,
        fx_quote: Option<FxQuote>,
        raw_primary: &NormalizedLegBook,
    ) -> Result<ResolvedPrimaryBook> {
        if !self.pending_position_confirmation
            && let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                self.core.check_unplanned_residual_adl_halt(now_ms)
        {
            self.halted = true;
            return Ok(ResolvedPrimaryBook::Early(PairStepOutcome::HaltedRisk {
                reason,
            }));
        }
        let allow_corrupt_fx_fallback = self.core.has_active_adl_delta_breach();
        let (primary_price_scale, fx_entry_blocked_reason, mut corrupt_fx_fallback) = match self
            .cfg
            .resolve_fx_scale(self.audit.requires_cross_stablecoin_peg, fx_quote, now_ms)
        {
            Ok((scale, reason)) => (scale, reason, false),
            Err(err) if allow_corrupt_fx_fallback => (
                Decimal::ONE,
                Some(format!("corrupt_fx_fallback:{err}")),
                true,
            ),
            Err(err) => return Err(err),
        };
        let (scale, fx_entry_blocked_reason, eval_primary) = if primary_price_scale == Decimal::ONE
        {
            (
                primary_price_scale,
                fx_entry_blocked_reason,
                raw_primary.clone(),
            )
        } else {
            match scale_book_prices(raw_primary, primary_price_scale) {
                Ok(scaled) => (primary_price_scale, fx_entry_blocked_reason, scaled),
                Err(err) if allow_corrupt_fx_fallback => {
                    corrupt_fx_fallback = true;
                    (
                        Decimal::ONE,
                        Some(format!("corrupt_fx_fallback:{err}")),
                        raw_primary.clone(),
                    )
                }
                Err(err) => return Err(err),
            }
        };
        Ok(ResolvedPrimaryBook::Ready(ReadyPrimaryBook {
            scale,
            fx_entry_blocked_reason,
            eval_primary,
            corrupt_fx_fallback,
        }))
    }

    /// Fetch leg books; when an authoritatively confirmed unplanned residual is active, enforce
    /// the 200 ms ADL SLA BEFORE awaiting books, bound the target leg's fetch to the remaining SLA
    /// budget, and never initiate or await slow/hung non-target leg REST calls.
    pub(super) async fn fetch_books_or_single_leg_rescue(
        &mut self,
        decision_now: &impl Fn() -> u64,
        sample: &mut (impl FnMut(&PairCapabilityAudit) -> Inputs + Send),
    ) -> Result<BookFetchOutcome> {
        let fetch_ms = decision_now();
        let residual_sla_timeout_ms = if let Some(since_ms) =
            self.confirmed_unplanned_residual_since_ms()
        {
            if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                self.core.check_unplanned_residual_adl_halt(fetch_ms)
            {
                self.halted = true;
                return Ok(BookFetchOutcome::Early(PairStepOutcome::HaltedRisk {
                    reason,
                }));
            }
            let timeout_ms = since_ms
                .saturating_add(self.core.config().adl_delta_breaker.halt_sla_ms)
                .saturating_sub(fetch_ms)
                .saturating_add(1);
            if let Some(open_leg) = self.confirmed_single_leg_residual_role() {
                return match open_leg {
                    LegRole::Primary => {
                        let p_timed =
                            fetch_within_sla(self.primary.fetch_book(fetch_ms), timeout_ms).await;
                        let post_ms = decision_now().max(fetch_ms);
                        let h_local = self.hedge.try_read_local_book_nonblocking(post_ms);
                        match p_timed {
                            Ok(Ok(raw_primary)) => {
                                if let Some(hedge_book) = h_local {
                                    Ok(BookFetchOutcome::Both(raw_primary, hedge_book))
                                } else {
                                    self.rescue_single_leg_primary(
                                        raw_primary,
                                        decision_now,
                                        sample,
                                        None,
                                    )
                                    .await
                                }
                            }
                            Ok(Err(p_err)) => {
                                self.core.reset_persist();
                                self.metrics.book_errors += 1;
                                if let Some(hedge_book) = h_local {
                                    let (_, maybe_hm) = metrics::record_surviving_hedge_quote(
                                        self.core.config(),
                                        post_ms,
                                        &hedge_book,
                                        &mut self.book_order,
                                    );
                                    if let Some(hm) = maybe_hm {
                                        self.core.record_hedge_mid_sample(post_ms, hm);
                                    }
                                }
                                if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                                    self.core.check_unplanned_residual_adl_halt(post_ms)
                                {
                                    self.halted = true;
                                    return Ok(BookFetchOutcome::Early(
                                        PairStepOutcome::HaltedRisk { reason },
                                    ));
                                }
                                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                                    reason: format!("primary_book_error:{p_err}"),
                                }))
                            }
                            Err(()) => {
                                self.core.reset_persist();
                                self.metrics.book_errors += 1;
                                let timeout_now = post_ms.max(fetch_ms.saturating_add(timeout_ms));
                                if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                                    self.core.check_unplanned_residual_adl_halt(timeout_now)
                                {
                                    self.halted = true;
                                    return Ok(BookFetchOutcome::Early(
                                        PairStepOutcome::HaltedRisk { reason },
                                    ));
                                }
                                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                                    reason: "primary_book_fetch_sla_timeout".to_owned(),
                                }))
                            }
                        }
                    }
                    LegRole::Hedge => {
                        match fetch_within_sla(self.hedge.fetch_book(fetch_ms), timeout_ms).await {
                            Ok(Ok(hedge_book)) => {
                                self.rescue_single_leg_hedge(hedge_book, decision_now, None)
                                    .await
                            }
                            Ok(Err(h_err)) => {
                                self.core.reset_persist();
                                self.metrics.book_errors += 1;
                                let now_ms = decision_now();
                                if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                                    self.core.check_unplanned_residual_adl_halt(now_ms)
                                {
                                    self.halted = true;
                                    return Ok(BookFetchOutcome::Early(
                                        PairStepOutcome::HaltedRisk { reason },
                                    ));
                                }
                                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                                    reason: format!("hedge_book_error:{h_err}"),
                                }))
                            }
                            Err(()) => {
                                self.core.reset_persist();
                                self.metrics.book_errors += 1;
                                let timeout_now = decision_now()
                                    .max(fetch_ms)
                                    .max(fetch_ms.saturating_add(timeout_ms));
                                if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                                    self.core.check_unplanned_residual_adl_halt(timeout_now)
                                {
                                    self.halted = true;
                                    return Ok(BookFetchOutcome::Early(
                                        PairStepOutcome::HaltedRisk { reason },
                                    ));
                                }
                                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                                    reason: "hedge_book_fetch_sla_timeout".to_owned(),
                                }))
                            }
                        }
                    }
                };
            }
            Some(timeout_ms)
        } else {
            None
        };

        let (p_book_res, h_book_res) = if let Some(timeout_ms) = residual_sla_timeout_ms {
            let dual_fut = async {
                tokio::join!(
                    self.primary.fetch_book(fetch_ms),
                    self.hedge.fetch_book(fetch_ms)
                )
            };
            match fetch_within_sla(dual_fut, timeout_ms).await {
                Ok(pair) => pair,
                Err(()) => {
                    self.core.reset_persist();
                    self.metrics.book_errors += 1;
                    let timeout_now = decision_now()
                        .max(fetch_ms)
                        .max(fetch_ms.saturating_add(timeout_ms));
                    if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                        self.core.check_unplanned_residual_adl_halt(timeout_now)
                    {
                        self.halted = true;
                        return Ok(BookFetchOutcome::Early(PairStepOutcome::HaltedRisk {
                            reason,
                        }));
                    }
                    return Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                        reason: "dual_book_fetch_sla_timeout".to_owned(),
                    }));
                }
            }
        } else {
            tokio::join!(
                self.primary.fetch_book(fetch_ms),
                self.hedge.fetch_book(fetch_ms)
            )
        };
        match (p_book_res, h_book_res) {
            (Ok(raw_primary), Ok(hedge_book)) => {
                Ok(BookFetchOutcome::Both(raw_primary, hedge_book))
            }
            (Ok(raw_primary), Err(h_err)) => {
                self.core.reset_persist();
                self.metrics.book_errors += 1;
                if !self.pending_position_confirmation
                    && self.core.has_single_leg_residual_on(PairedLeg::Primary)
                {
                    return self
                        .rescue_single_leg_primary(
                            raw_primary,
                            decision_now,
                            sample,
                            Some(format!("hedge_book_error:{h_err}")),
                        )
                        .await;
                }
                let now_ms = decision_now();
                metrics::record_primary_quote(
                    self.core.config(),
                    now_ms,
                    &raw_primary,
                    &mut self.book_order.primary_quote,
                );
                if !self.pending_position_confirmation
                    && let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                        self.core.check_unplanned_residual_adl_halt(now_ms)
                {
                    self.halted = true;
                    return Ok(BookFetchOutcome::Early(PairStepOutcome::HaltedRisk {
                        reason,
                    }));
                }
                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                    reason: format!("hedge_book_error:{h_err}"),
                }))
            }
            (Err(p_err), Ok(hedge_book)) => {
                self.core.reset_persist();
                self.metrics.book_errors += 1;
                if !self.pending_position_confirmation
                    && self.core.has_single_leg_residual_on(PairedLeg::Hedge)
                {
                    return self
                        .rescue_single_leg_hedge(
                            hedge_book,
                            decision_now,
                            Some(format!("primary_book_error:{p_err}")),
                        )
                        .await;
                }
                let h_now = decision_now();
                let (_, maybe_hm) = metrics::record_surviving_hedge_quote(
                    self.core.config(),
                    h_now,
                    &hedge_book,
                    &mut self.book_order,
                );
                if let Some(hm) = maybe_hm {
                    self.core.record_hedge_mid_sample(h_now, hm);
                }
                if !self.pending_position_confirmation
                    && let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                        self.core.check_unplanned_residual_adl_halt(h_now)
                {
                    self.halted = true;
                    return Ok(BookFetchOutcome::Early(PairStepOutcome::HaltedRisk {
                        reason,
                    }));
                }
                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                    reason: format!("primary_book_error:{p_err}"),
                }))
            }
            (Err(p_err), Err(_)) => {
                self.core.reset_persist();
                self.metrics.book_errors += 1;
                if !self.pending_position_confirmation {
                    let now_ms = decision_now();
                    if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                        self.core.check_unplanned_residual_adl_halt(now_ms)
                    {
                        self.halted = true;
                        return Ok(BookFetchOutcome::Early(PairStepOutcome::HaltedRisk {
                            reason,
                        }));
                    }
                }
                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                    reason: format!("primary_book_error:{p_err}"),
                }))
            }
        }
    }

    pub(crate) async fn step_live(
        &mut self,
        clock: &impl Clock,
        fx: impl FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
        mut blocked: impl FnMut(u64) -> Option<&'static str> + Send,
    ) -> Result<PairStepOutcome> {
        self.step_live_with_valuation(clock, fx, move |ts, _| blocked(ts))
            .await
    }

    pub(crate) async fn step_live_with_valuation(
        &mut self,
        clock: &impl Clock,
        mut fx: impl FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
        mut blocked: impl FnMut(u64, SlotValuation) -> Option<&'static str> + Send,
    ) -> Result<PairStepOutcome> {
        self.step_sampled(
            || clock.now_unix_ms(),
            &mut |audit| {
                let now_ms = clock.now_unix_ms();
                Inputs {
                    now_ms,
                    regime: session_regime_at(now_ms),
                    fx: if audit.requires_cross_stablecoin_peg {
                        fx(&audit.primary_settlement, &audit.hedge_settlement, now_ms)
                    } else {
                        None
                    },
                }
            },
            &mut blocked,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(in super::super) async fn dispatch_leg(
        &mut self,
        leg: LegRole,
        purpose: OrderPurpose,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        tif: OrderTimeInForce,
        reduce_only: bool,
        now_ms: u64,
        mut entry: Option<Guard<'_>>,
    ) -> Result<VenueOrderResult> {
        ensure!(
            matches!(purpose, OrderPurpose::Entry) == entry.is_some(),
            "entry guard mismatch"
        );
        let epoch = self
            .journal
            .as_ref()
            .map_or(1, ExecutionJournal::session_epoch);
        let seq = self
            .seq_counter
            .checked_add(1)
            .context("pair sequence exhausted")?;
        let client_order_id = self.namespace.client_id(epoch, leg, purpose, seq)?;
        self.seq_counter = seq;
        let req = VenueOrderReq {
            client_order_id,
            is_buy,
            qty,
            limit_price,
            tif,
            reduce_only,
        };
        let port: &dyn VenuePort = match leg {
            LegRole::Primary => &self.primary,
            LegRole::Hedge => &self.hedge,
        };
        let mut append = |record: &Record| {
            if let Some(journal) = &mut self.journal {
                journal.append(record)?;
            }
            Ok(())
        };
        super::super::dispatch::submit_journaled(port, &req, now_ms, |record| {
            let Some(gate) = entry
                .as_mut()
                .filter(|_| matches!(record, Record::IntentPendingCreate { .. }))
            else {
                return append(&record);
            };
            let mut check = || {
                gate.check(
                    &self.cfg,
                    self.core.config(),
                    &self.audit,
                    self.daily_loss.risk_scale(),
                    self.entry_cooldown_until_ms,
                )
            };
            check()?;
            append(&record)?;
            // Still inside the synchronous pre-send callback. If cancellation cannot
            // be persisted, propagate the journal failure and keep the intent unresolved.
            if let Err(block) = check() {
                append(&Record::IntentCancelledLocally {
                    client_id: req.client_order_id.clone(),
                    reason: block.reason.clone(),
                    journal_ns: JournalNs(block.now_ms.saturating_mul(1_000_000)),
                })?;
                return Err(block.into());
            }
            Ok(())
        })
        .await
        .with_context(|| {
            format!(
                "{} venue ({}) submit_order failed",
                leg.as_str(),
                port.spec().venue
            )
        })
    }
}

#[cfg(test)]
#[path = "pair_basis_single_leg_stall_tests.rs"]
mod single_leg_stall_tests;
