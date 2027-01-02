//! Read-only revalidation of a new pair's first order and open-leg book fetch helpers.

#[path = "pair_basis_exit_guard.rs"]
mod exit_guard;
#[path = "pair_basis_entry_guard.rs"]
mod guard;

use super::super::{ResolvedFx, scale_book_prices_sided};
use super::*;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::tail_risk::PairedLeg;
use aleph_domain::{Clock, JournalNs};
use aleph_exec::journal::ExecutionJournalRecord as Record;

#[cfg(test)]
#[cfg(feature = "legacy-routes")]
pub(crate) use exit_guard::compute_passive_post_only_price;
pub(in super::super) use exit_guard::{DispatchGate, ExitDispatchPlan, ExitGuard};
pub(crate) use exit_guard::{PassivePriceInputs, prepare_passive_leg1_price};
pub(in crate::strategy::pair_basis) use exit_guard::{
    classify_pair_plan_reason, hedge_book_allows_exit, passive_exit_plan_allows,
    ports_imminent_passive_preempt,
};
pub(in crate::strategy::pair_basis) use guard::Sample;
pub(in super::super) use guard::{
    BlockCheck, Blocked, EntryDispatchPlan, FastBookObservation, Guard, Inputs,
    combined_spread_bps, entry_passes_funding_carry_floor, observe_fast_book,
};
pub(crate) use guard::{EntryGateDecision, SlotValuation};

pub(super) enum BookFetchOutcome {
    Both(NormalizedLegBook, NormalizedLegBook, u64, u64),
    Early(PairStepOutcome),
}

pub(super) struct ReadyPrimaryBook {
    pub(super) scales: FxScaleTriple,
    pub(super) fx_entry_blocked_reason: Option<String>,
    pub(super) fx_parity_fallback: bool,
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
        clock: &impl Clock,
        sample: &mut (impl FnMut(&PairCapabilityAudit) -> Inputs + Send),
        floor_ms: u64,
        fallback_reason: Option<String>,
    ) -> Result<BookFetchOutcome> {
        self.core.reset_persist();
        let decision = sample(&self.audit);
        let now_ms = decision.now_ms.max(floor_ms);
        if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
            self.core.check_unplanned_residual_adl_halt(now_ms)
        {
            self.halt_risk_flatten_allowed();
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
        let resolved_fx = self
            .cfg
            .resolve_fx(
                self.audit.requires_cross_stablecoin_peg,
                decision.fx,
                now_ms,
            )
            .unwrap_or_else(|_| ResolvedFx::same_currency());
        let (fx_scales, eval_primary) =
            match scale_book_prices_sided(&raw_primary, resolved_fx.scales) {
                Ok(scaled) => (resolved_fx.scales, scaled),
                Err(_) => (FxScaleTriple::PARITY, raw_primary.clone()),
            };
        if let Some(action) =
            self.core
                .on_single_leg_residual_book(now_ms, PairedLeg::Primary, &eval_primary)
        {
            return Ok(BookFetchOutcome::Early(match action {
                BasisCoreAction::HaltAndFlatten { reason, .. } => {
                    self.halt_risk_flatten_allowed();
                    PairStepOutcome::HaltedRisk { reason }
                }
                BasisCoreAction::EmergencyReducePrimary {
                    is_buy,
                    qty,
                    limit_price,
                    ..
                } => {
                    let s = fx_scales.for_primary_side(is_buy);
                    let Some((native_px, eff_s)) = self.unscale_primary_limit_checked(
                        &raw_primary,
                        is_buy,
                        limit_price,
                        s,
                        true,
                    ) else {
                        self.core.clear_undispatched_in_flight();
                        return Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                            reason: "invalid_primary_fx_unscale".to_owned(),
                        }));
                    };
                    let fx_arg = super::cash::SingleReduceFx {
                        primary_price_scale: eff_s,
                        decision_fx: decision.fx.filter(|_| !resolved_fx.parity_fallback),
                        sample: Some(sample),
                    };
                    self.execute_single_reduce(
                        LegRole::Primary,
                        is_buy,
                        qty,
                        native_px,
                        fx_arg,
                        &raw_primary,
                        p_order,
                        None,
                        now_ms,
                        clock,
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
        clock: &impl Clock,
        sample: &mut (impl FnMut(&PairCapabilityAudit) -> Inputs + Send),
        floor_ms: u64,
        fallback_reason: Option<String>,
    ) -> Result<BookFetchOutcome> {
        self.core.reset_persist();
        let h_now = clock.now_unix_ms().max(floor_ms);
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
                    self.halt_risk_flatten_allowed();
                    PairStepOutcome::HaltedRisk { reason }
                }
                BasisCoreAction::EmergencyReduceHedge {
                    is_buy,
                    qty,
                    limit_price,
                    ..
                } => {
                    let fx_arg = super::cash::SingleReduceFx {
                        primary_price_scale: Decimal::ONE,
                        decision_fx: None,
                        sample: Some(sample),
                    };
                    self.execute_single_reduce(
                        LegRole::Hedge,
                        is_buy,
                        qty,
                        limit_price,
                        fx_arg,
                        &hedge_book,
                        h_order,
                        None,
                        h_now,
                        clock,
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
            self.halt_risk_flatten_allowed();
            return Ok(ResolvedPrimaryBook::Early(PairStepOutcome::HaltedRisk {
                reason,
            }));
        }
        let allow_corrupt_fx_fallback = self.core.has_active_adl_delta_breach()
            || self.core.is_material_paired_exit_adl_breach();
        let (
            resolved_scales,
            fx_entry_blocked_reason,
            mut fx_parity_fallback,
            mut corrupt_fx_fallback,
        ) = match self
            .cfg
            .resolve_fx(self.audit.requires_cross_stablecoin_peg, fx_quote, now_ms)
        {
            Ok(fx) => (fx.scales, fx.entry_block_reason, fx.parity_fallback, false),
            Err(err) if allow_corrupt_fx_fallback => (
                FxScaleTriple::PARITY,
                Some(format!("corrupt_fx_fallback:{err}")),
                true,
                true,
            ),
            Err(err) => return Err(err),
        };
        let (scales, fx_entry_blocked_reason, eval_primary) =
            match scale_book_prices_sided(raw_primary, resolved_scales) {
                Ok(scaled) => (resolved_scales, fx_entry_blocked_reason, scaled),
                Err(err) if allow_corrupt_fx_fallback => {
                    fx_parity_fallback = true;
                    corrupt_fx_fallback = true;
                    (
                        FxScaleTriple::PARITY,
                        Some(format!("corrupt_fx_fallback:{err}")),
                        raw_primary.clone(),
                    )
                }
                Err(err) => return Err(err),
            };
        Ok(ResolvedPrimaryBook::Ready(ReadyPrimaryBook {
            scales,
            fx_entry_blocked_reason,
            fx_parity_fallback,
            eval_primary,
            corrupt_fx_fallback,
        }))
    }

    fn adl_halt_or_hold(&mut self, now_ms: u64, hold_reason: String) -> BookFetchOutcome {
        if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
            self.core.check_unplanned_residual_adl_halt(now_ms)
        {
            self.halt_risk_flatten_allowed();
            return BookFetchOutcome::Early(PairStepOutcome::HaltedRisk { reason });
        }
        if !self.core.has_active_adl_delta_breach()
            && let Some(reason) = self.core.record_blocked_forced_exit_if_breach(now_ms)
        {
            self.halt_risk_flatten_allowed();
            return BookFetchOutcome::Early(PairStepOutcome::HaltedRisk { reason });
        }
        BookFetchOutcome::Early(PairStepOutcome::Hold {
            reason: hold_reason,
        })
    }

    /// Fetch leg books; when an authoritatively confirmed unplanned residual is active, enforce
    /// the 200 ms ADL SLA BEFORE awaiting books, bound the target leg's fetch to the remaining SLA
    /// budget, and never initiate or await slow/hung non-target leg REST calls.
    pub(super) async fn fetch_books_or_single_leg_rescue(
        &mut self,
        clock: &impl Clock,
        sample: &mut (impl FnMut(&PairCapabilityAudit) -> Inputs + Send),
    ) -> Result<BookFetchOutcome> {
        let fetch_ms = clock.now_unix_ms();
        let start_mono_ns = clock.now_monotonic_ns().0;
        let sample_now = || {
            let elapsed = clock.now_monotonic_ns().0.saturating_sub(start_mono_ns) / 1_000_000;
            clock.now_unix_ms().max(fetch_ms.saturating_add(elapsed))
        };
        let residual_sla_timeout_ms = if let Some(since_ms) =
            self.confirmed_unplanned_residual_since_ms()
        {
            if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                self.core.check_unplanned_residual_adl_halt(fetch_ms)
            {
                self.halt_risk_flatten_allowed();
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
                        let post_ms = sample_now();
                        let h_local = self.hedge.try_read_local_book_nonblocking(post_ms);
                        match p_timed {
                            Ok(Ok(raw_primary)) => {
                                if let Some(hedge_book) = h_local {
                                    Ok(BookFetchOutcome::Both(
                                        raw_primary,
                                        hedge_book,
                                        fetch_ms,
                                        post_ms,
                                    ))
                                } else {
                                    self.rescue_single_leg_primary(
                                        raw_primary,
                                        clock,
                                        sample,
                                        post_ms,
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
                                Ok(self.adl_halt_or_hold(
                                    post_ms,
                                    format!("primary_book_error:{p_err}"),
                                ))
                            }
                            Err(()) => {
                                self.core.reset_persist();
                                self.metrics.book_errors += 1;
                                let timeout_now = post_ms.max(fetch_ms.saturating_add(timeout_ms));
                                Ok(self.adl_halt_or_hold(
                                    timeout_now,
                                    "primary_book_fetch_sla_timeout".to_owned(),
                                ))
                            }
                        }
                    }
                    LegRole::Hedge => {
                        match fetch_within_sla(self.hedge.fetch_book(fetch_ms), timeout_ms).await {
                            Ok(Ok(hedge_book)) => {
                                let post_ms = sample_now();
                                self.rescue_single_leg_hedge(
                                    hedge_book, clock, sample, post_ms, None,
                                )
                                .await
                            }
                            Ok(Err(h_err)) => {
                                self.core.reset_persist();
                                self.metrics.book_errors += 1;
                                Ok(self.adl_halt_or_hold(
                                    sample_now(),
                                    format!("hedge_book_error:{h_err}"),
                                ))
                            }
                            Err(()) => {
                                self.core.reset_persist();
                                self.metrics.book_errors += 1;
                                let timeout_now =
                                    sample_now().max(fetch_ms.saturating_add(timeout_ms));
                                Ok(self.adl_halt_or_hold(
                                    timeout_now,
                                    "hedge_book_fetch_sla_timeout".to_owned(),
                                ))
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
                    let timeout_now = sample_now().max(fetch_ms.saturating_add(timeout_ms));
                    return Ok(self
                        .adl_halt_or_hold(timeout_now, "dual_book_fetch_sla_timeout".to_owned()));
                }
            }
        } else {
            tokio::join!(
                self.primary.fetch_book(fetch_ms),
                self.hedge.fetch_book(fetch_ms)
            )
        };
        match (p_book_res, h_book_res) {
            (Ok(raw_primary), Ok(hedge_book)) => Ok(BookFetchOutcome::Both(
                raw_primary,
                hedge_book,
                fetch_ms,
                sample_now(),
            )),
            (Ok(raw_primary), Err(h_err)) => {
                self.core.reset_persist();
                self.metrics.book_errors += 1;
                let post_ms = sample_now();
                if !self.pending_position_confirmation
                    && self.core.has_single_leg_residual_on(PairedLeg::Primary)
                {
                    return self
                        .rescue_single_leg_primary(
                            raw_primary,
                            clock,
                            sample,
                            post_ms,
                            Some(format!("hedge_book_error:{h_err}")),
                        )
                        .await;
                }
                let now_ms = post_ms;
                metrics::record_primary_quote(
                    self.core.config(),
                    now_ms,
                    &raw_primary,
                    &mut self.book_order.primary_quote,
                );
                let hold = format!("hedge_book_error:{h_err}");
                if !self.pending_position_confirmation {
                    return Ok(self.adl_halt_or_hold(now_ms, hold));
                }
                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                    reason: hold,
                }))
            }
            (Err(p_err), Ok(hedge_book)) => {
                self.core.reset_persist();
                self.metrics.book_errors += 1;
                let h_now = sample_now();
                if !self.pending_position_confirmation
                    && self.core.has_single_leg_residual_on(PairedLeg::Hedge)
                {
                    return self
                        .rescue_single_leg_hedge(
                            hedge_book,
                            clock,
                            sample,
                            h_now,
                            Some(format!("primary_book_error:{p_err}")),
                        )
                        .await;
                }
                let (_, maybe_hm) = metrics::record_surviving_hedge_quote(
                    self.core.config(),
                    h_now,
                    &hedge_book,
                    &mut self.book_order,
                );
                if let Some(hm) = maybe_hm {
                    self.core.record_hedge_mid_sample(h_now, hm);
                }
                let hold = format!("primary_book_error:{p_err}");
                if !self.pending_position_confirmation {
                    return Ok(self.adl_halt_or_hold(h_now, hold));
                }
                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                    reason: hold,
                }))
            }
            (Err(p_err), Err(_)) => {
                self.core.reset_persist();
                self.metrics.book_errors += 1;
                let hold = format!("primary_book_error:{p_err}");
                if !self.pending_position_confirmation {
                    return Ok(self.adl_halt_or_hold(sample_now(), hold));
                }
                Ok(BookFetchOutcome::Early(PairStepOutcome::Hold {
                    reason: hold,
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
        fx: impl FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
        blocked: impl FnMut(u64, SlotValuation) -> Option<&'static str> + Send,
    ) -> Result<PairStepOutcome> {
        self.step_live_with_valuation_and_daily_loss(clock, fx, None, blocked)
            .await
    }

    pub(crate) async fn step_live_with_valuation_and_daily_loss(
        &mut self,
        clock: &impl Clock,
        fx: impl FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
        external_daily_loss: Option<&DailyLossGuard>,
        mut blocked: impl FnMut(u64, SlotValuation) -> Option<&'static str> + Send,
    ) -> Result<PairStepOutcome> {
        self.step_live_with_entry_gate(
            clock,
            fx,
            external_daily_loss,
            move |ts, val| match blocked(ts, val) {
                Some(reason) => EntryGateDecision::Block(reason),
                None => EntryGateDecision::Allow,
            },
        )
        .await
    }

    pub(crate) async fn step_live_with_entry_gate(
        &mut self,
        clock: &impl Clock,
        mut fx: impl FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
        external_daily_loss: Option<&DailyLossGuard>,
        mut gate: impl FnMut(u64, SlotValuation) -> EntryGateDecision + Send,
    ) -> Result<PairStepOutcome> {
        let is_eq = route::is_equity_pair(&self.cfg);
        self.step_sampled(
            clock,
            true,
            external_daily_loss,
            &mut |audit| {
                let now_ms = clock.now_unix_ms();
                Inputs {
                    now_ms,
                    regime: route::regime_for(now_ms, is_eq),
                    fx: if audit.requires_cross_stablecoin_peg {
                        fx(&audit.primary_settlement, &audit.hedge_settlement, now_ms)
                    } else {
                        None
                    },
                }
            },
            &mut gate,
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
        gate: DispatchGate<'_, '_, '_, '_>,
    ) -> Result<VenueOrderResult> {
        let urgent = !matches!(purpose, OrderPurpose::Hedge);
        self.dispatch_leg_with_urgency(
            leg,
            purpose,
            is_buy,
            qty,
            limit_price,
            tif,
            reduce_only,
            now_ms,
            urgent,
            gate,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(in super::super) async fn dispatch_leg_with_urgency(
        &mut self,
        leg: LegRole,
        purpose: OrderPurpose,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        tif: OrderTimeInForce,
        reduce_only: bool,
        now_ms: u64,
        urgent: bool,
        mut gate: DispatchGate<'_, '_, '_, '_>,
    ) -> Result<VenueOrderResult> {
        ensure!(
            matches!(purpose, OrderPurpose::Entry) == matches!(gate, DispatchGate::Entry(_)),
            "entry guard mismatch"
        );
        if matches!(gate, DispatchGate::VoluntaryExit(_)) {
            ensure!(
                matches!(purpose, OrderPurpose::Exit | OrderPurpose::PassiveExit) && reduce_only,
                "voluntary exit guard mismatch"
            );
        }
        let client_order_id = self.allocate_id(leg, purpose)?;
        let req = VenueOrderReq {
            client_order_id,
            is_buy,
            qty,
            limit_price,
            tif,
            reduce_only,
        };
        let pre_entry_cash_block = self.incomplete_cash_or_reserve_entry_block(now_ms, None);
        let port: &dyn VenuePort = match leg {
            LegRole::Primary => &self.primary,
            LegRole::Hedge => &self.hedge,
        };
        let limits = self.passive_sweep();
        let mut append = |record: &Record| -> Result<()> {
            if let Some(journal) = &mut self.journal {
                journal.append(record)?;
            }
            Ok(())
        };
        let journal = |record| {
            if !matches!(record, Record::IntentPendingCreate { .. }) {
                return append(&record);
            }
            let mut check = || {
                match &mut gate {
                    DispatchGate::None => {}
                    DispatchGate::Entry(entry_gate) => {
                        if let Some(reason) = pre_entry_cash_block {
                            return Err(Blocked {
                                reason: reason.into(),
                                now_ms,
                            });
                        }
                        entry_gate.check(
                            &self.cfg,
                            &self.core,
                            &self.leg2_jump_tracker,
                            &self.audit,
                            self.daily_loss.risk_scale(),
                            self.entry_cooldown_until_ms,
                            &self.primary,
                            &self.hedge,
                        )?;
                    }
                    DispatchGate::VoluntaryExit(exit_gate) => {
                        exit_gate.check(
                            &self.cfg,
                            &self.core,
                            &self.audit,
                            &self.primary,
                            &self.hedge,
                        )?;
                    }
                }
                if matches!(purpose, OrderPurpose::PassiveExit | OrderPurpose::Entry)
                    && self
                        .passive_reconcile_at
                        .is_some_and(|due| tokio::time::Instant::now() >= due)
                {
                    return Err(Blocked {
                        reason: "reconcile_due".into(),
                        now_ms,
                    });
                }
                Ok(())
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
            self.route.note_submission(tif);
            Ok(())
        };
        match &self.shutdown_state.passive {
            Some(fences) => {
                fences
                    .submit_fenced_reduction(port, &req, now_ms, journal)
                    .await
            }
            None => {
                super::super::dispatch::submit_journaled_mode(
                    port, &req, now_ms, urgent, journal, &limits,
                )
                .await
            }
        }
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
