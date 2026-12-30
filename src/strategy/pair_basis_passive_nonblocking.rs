//! Non-blocking, tick-driven passive Leg-1 exit state machine for 38-slot portfolios.
//!
//! Eliminates head-of-line `tokio::time::sleep` stalls across multi-slot portfolios while
//! preserving full parity with blocking [`super::dispatch_passive_leg1_exit`]: fail-closed
//! stale/REST hedge-book supervision, `observe_supervised_leg_book` valuation & jump-velocity
//! updates, `passive_reconcile_at` checkpoint truncation, crash-safe immediate OID journaling,
//! retryable cancellation, long-wait DMS renewal, and async pre-shutdown draining.

use super::{SupervisedSecondBook, hedge_book_allows_exit, observe_passive_receipt};
use crate::runtime::venue_port::{
    LegRole, VenueOrderReq, VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::exec::metrics::{LegQuoteOrder, observe_supervised_leg_book};
use crate::strategy::pair_basis::exec::paired_finish::PairedFinishCtx;
use crate::strategy::pair_basis::exec::route::Candidate as RouteCandidate;
use crate::strategy::pair_basis::{PairBasisCoordinator, PairStepOutcome};
use aleph_domain::Clock;
use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::time::{Duration, Instant};

const NONBLOCKING_FAST_WAKE_MS: u64 = 20;
const NONBLOCKING_WS_POLL_MS: u64 = 150;
const NONBLOCKING_REST_BOOK_POLL_MS: u64 = 250;
const CANCEL_SETTLE_GRACE_MS: u64 = 2_000;
const PASSIVE_DMS_RENEW_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassiveExitPhase {
    Resting,
    Canceling {
        cancel_deadline: Instant,
        cancel_ok: bool,
        canceled_with_oid: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ActivePassiveExit {
    pub req: VenueOrderReq,
    pub progress: VenueOrderResult,
    pub first_leg: LegRole,
    pub primary_price_scale: Decimal,
    pub exit_bp: f64,
    pub cancel_edge_floor_bps: f64,
    pub started_at: Instant,
    pub configured_deadline: Instant,
    pub deadline: Instant,
    pub reconcile_truncated: bool,
    pub has_fast_book: bool,
    pub next_fast_wake_at: Instant,
    pub next_poll_at: Instant,
    pub next_rest_book_poll_at: Instant,
    pub last_dms_renew_at: Instant,
    pub phase: PassiveExitPhase,
    pub cancel_reason: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub enum PassiveStepResult {
    StillActive { next_wake_at: Instant },
    Settled(VenueOrderResult),
}

impl ActivePassiveExit {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        req: VenueOrderReq,
        initial: VenueOrderResult,
        first_leg: LegRole,
        primary_price_scale: Decimal,
        wait_ms: u64,
        exit_bp: f64,
        cancel_edge_floor_bps: f64,
        now_mono: Instant,
        has_fast_terminal: bool,
    ) -> Self {
        let poll_ms = if has_fast_terminal {
            NONBLOCKING_WS_POLL_MS
        } else {
            NONBLOCKING_FAST_WAKE_MS
        };
        let configured_deadline = now_mono + Duration::from_millis(wait_ms);
        Self {
            req,
            progress: initial,
            first_leg,
            primary_price_scale: if primary_price_scale > Decimal::ZERO {
                primary_price_scale
            } else {
                Decimal::ONE
            },
            exit_bp,
            cancel_edge_floor_bps,
            started_at: now_mono,
            configured_deadline,
            deadline: configured_deadline,
            reconcile_truncated: false,
            has_fast_book: true,
            next_fast_wake_at: now_mono + Duration::from_millis(NONBLOCKING_FAST_WAKE_MS),
            next_poll_at: now_mono + Duration::from_millis(poll_ms),
            next_rest_book_poll_at: now_mono,
            last_dms_renew_at: now_mono,
            phase: PassiveExitPhase::Resting,
            cancel_reason: None,
        }
    }

    /// Bind second-leg fast-book capability and any periodic reconcile checkpoint deadline.
    #[must_use]
    pub fn with_supervision_options(
        mut self,
        has_fast_book: bool,
        reconcile_due: Option<Instant>,
    ) -> Self {
        self.has_fast_book = has_fast_book;
        self.apply_reconcile_due(reconcile_due);
        self
    }

    pub fn apply_reconcile_due(&mut self, reconcile_due: Option<Instant>) {
        if let Some(due) = reconcile_due
            && due < self.deadline
        {
            self.deadline = due;
            self.reconcile_truncated = true;
        }
    }

    pub fn next_wake_at(&self) -> Instant {
        match self.phase {
            PassiveExitPhase::Resting => {
                let mut wake = self
                    .deadline
                    .min(self.next_fast_wake_at)
                    .min(self.next_poll_at);
                if !self.has_fast_book {
                    wake = wake.min(self.next_rest_book_poll_at);
                }
                wake
            }
            PassiveExitPhase::Canceling {
                cancel_deadline, ..
            } => cancel_deadline
                .min(self.next_fast_wake_at)
                .min(self.next_poll_at),
        }
    }
}

/// Coordinator-owned in-flight non-blocking passive Leg-1 exit awaiting terminal settlement.
pub(in crate::strategy::pair_basis) struct PendingPassiveExit {
    pub(in crate::strategy::pair_basis) active: ActivePassiveExit,
    pub(in crate::strategy::pair_basis) finish_ctx: PairedFinishCtx,
    pub(in crate::strategy::pair_basis) start_mono_ns: u64,
    pub(in crate::strategy::pair_basis) had_initial_order_id: bool,
    pub(in crate::strategy::pair_basis) last_supervised: Option<SupervisedSecondBook>,
    pub(in crate::strategy::pair_basis) route_candidate: Option<RouteCandidate>,
    pub(in crate::strategy::pair_basis) preempted_for_imminent_funding: bool,
    pub(in crate::strategy::pair_basis) preempted_for_cap_rotation:
        Option<crate::strategy::basis_rotation::RotationExitOverride>,
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub fn has_active_passive_exit(&self) -> bool {
        self.active_passive_exit.is_some()
    }

    pub fn next_passive_wake_at(&self) -> Option<Instant> {
        self.active_passive_exit
            .as_ref()
            .map(|p| p.active.next_wake_at())
    }

    /// Gracefully cancel, verify terminal settlement, journal, and hedge any resting non-blocking
    /// passive exit before shutdown flatten/verification runs (failing closed on timeout).
    pub(crate) async fn drain_active_passive_exit_for_shutdown(
        &mut self,
        now_ms_fn: &impl Fn() -> u64,
        until: Instant,
    ) -> Result<Option<PairStepOutcome>> {
        while self.active_passive_exit.is_some() {
            let res = self
                .step_active_passive_exit_inner(
                    now_ms_fn,
                    &|| 0,
                    Some("alo_shutdown_drain"),
                    Some(until),
                    None,
                )
                .await;
            if self.active_passive_exit.is_none() {
                self.log_route(&res);
                return res.map(Some);
            }
            let _ = res?;
            let now = Instant::now();
            if now < until {
                let wake = self.next_passive_wake_at().unwrap_or(until).min(until);
                let sleep = wake
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(NONBLOCKING_FAST_WAKE_MS));
                if !sleep.is_zero() {
                    tokio::time::sleep(sleep).await;
                }
            }
        }
        Ok(None)
    }

    pub(in crate::strategy::pair_basis) async fn step_active_passive_exit(
        &mut self,
        clock: &impl Clock,
        sample: &mut (
                 impl FnMut(
            &crate::runtime::venue_port::PairCapabilityAudit,
        ) -> super::super::exec::entry::Inputs
                 + Send
             ),
    ) -> Result<PairStepOutcome> {
        let mut force_reason = self
            .confirmed_unplanned_residual_since_ms()
            .map(|_| "alo_residual_preempt");
        let now_ms_fn = || clock.now_unix_ms();
        self.observe_leg_funding_settlements_with_cached_mark(now_ms_fn());
        let mono_ns_fn = || clock.now_monotonic_ns().0;
        let audit = self.audit().clone();
        if audit.requires_cross_stablecoin_peg
            && let Some(pending) = self.active_passive_exit.as_mut()
        {
            let live = sample(&audit);
            let fx_now = live.now_ms.max(now_ms_fn());
            let is_resting = matches!(pending.active.phase, PassiveExitPhase::Resting);
            match self.cfg.resolve_fx(true, live.fx, fx_now) {
                Ok(fx) if !fx.parity_fallback => {
                    let primary_is_buy =
                        (pending.active.first_leg == LegRole::Primary) == pending.active.req.is_buy;
                    let sided = fx.for_primary_side(primary_is_buy);
                    if is_resting {
                        pending.active.primary_price_scale = sided;
                    }
                    pending.finish_ctx.primary_price_scale = sided;
                    pending.finish_ctx.decision_fx = live.fx;
                }
                _ => {
                    pending.finish_ctx.decision_fx = None;
                    if is_resting {
                        force_reason = force_reason.or(Some("alo_fx_untrusted"));
                    }
                }
            }
        }
        if force_reason.is_none() {
            force_reason = self.maybe_preempt_resting_passive_for_imminent_funding(now_ms_fn());
        }
        if force_reason.is_none() {
            force_reason = self.maybe_preempt_resting_passive_for_cap_rotation(now_ms_fn());
        }
        self.step_active_passive_exit_inner(
            &now_ms_fn,
            &mono_ns_fn,
            force_reason,
            None,
            Some(sample),
        )
        .await
    }

    async fn step_active_passive_exit_inner(
        &mut self,
        now_ms_fn: &impl Fn() -> u64,
        mono_ns_fn: &impl Fn() -> u64,
        force_cancel_reason: Option<&'static str>,
        cancel_deadline_cap: Option<Instant>,
        live_fx_sample: Option<&mut super::super::exec::entry::Sample<'_>>,
    ) -> Result<PairStepOutcome> {
        let Some(mut pending) = self.active_passive_exit.take() else {
            return Ok(PairStepOutcome::Hold {
                reason: "no_active_passive_exit".to_owned(),
            });
        };
        pending.active.apply_reconcile_due(
            self.passive_reconcile_at
                .map(tokio::time::Instant::into_std),
        );
        let start_mono = pending.start_mono_ns;
        let base_ms = pending.finish_ctx.now_ms;
        let started_at = pending.active.started_at;
        let sample_now = || {
            let cur_mono = mono_ns_fn();
            let mono_elapsed = if cur_mono >= start_mono && cur_mono > 0 {
                (cur_mono - start_mono) / 1_000_000
            } else {
                u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
            };
            now_ms_fn().max(base_ms.saturating_add(mono_elapsed))
        };
        let now_ms = sample_now();
        let now_mono = Instant::now();
        let first_leg = pending.active.first_leg;
        let second_leg = first_leg.other();
        let leg2_guard_cfg = self.cfg.leg2_liquidity_guard;
        let core = &mut self.core;
        let book_order = &mut self.book_order;
        let leg2_jump = &mut self.leg2_jump_tracker;
        let last_sup = &mut pending.last_supervised;
        let mut on_second_book = |obs_ms: u64, book: NormalizedLegBook| {
            let order = observe_supervised_leg_book(core, book_order, second_leg, obs_ms, &book);
            if leg2_guard_cfg.enabled
                && leg2_guard_cfg.max_leg2_abs_move_bps > 0.0
                && leg2_guard_cfg.jump_window_ms > 0
            {
                let trusted = matches!(
                    order,
                    LegQuoteOrder::Fresh { .. } | LegQuoteOrder::SameSourceDuplicate { .. }
                ) && match second_leg {
                    LegRole::Primary => core.config().primary_book_problem(obs_ms, &book).is_none(),
                    LegRole::Hedge => core.config().hedge_book_problem(obs_ms, &book).is_none(),
                };
                if trusted
                    && let (Some(bid), Some(ask)) = (book.bid_px.to_f64(), book.ask_px.to_f64())
                    && bid.is_finite()
                    && ask.is_finite()
                    && ask > 0.0
                {
                    leg2_jump.record(obs_ms, 0.5 * (bid + ask), leg2_guard_cfg.jump_window_ms);
                }
            }
            *last_sup = Some((book, order, obs_ms));
        };
        let step = match first_leg {
            LegRole::Primary => {
                poll_passive_exit_once_observed(
                    &mut pending.active,
                    &self.primary,
                    &self.hedge,
                    now_ms,
                    now_mono,
                    force_cancel_reason,
                    cancel_deadline_cap,
                    &mut on_second_book,
                )
                .await
            }
            LegRole::Hedge => {
                poll_passive_exit_once_observed(
                    &mut pending.active,
                    &self.hedge,
                    &self.primary,
                    now_ms,
                    now_mono,
                    force_cancel_reason,
                    cancel_deadline_cap,
                    &mut on_second_book,
                )
                .await
            }
        };
        match step {
            Ok(PassiveStepResult::StillActive { .. }) => {
                if !pending.had_initial_order_id
                    && pending.active.progress.exchange_order_id.is_some()
                {
                    let oid_ms = sample_now();
                    self.journal_terminal(&pending.active.progress, oid_ms)?;
                    pending.had_initial_order_id = true;
                }
                self.active_passive_exit = Some(pending);
                Ok(PairStepOutcome::Hold {
                    reason: "passive_exit_resting".to_owned(),
                })
            }
            Ok(PassiveStepResult::Settled(leg1)) => {
                if pending.active.reconcile_truncated
                    && let Some(due) = self.passive_reconcile_at
                {
                    let mut end =
                        tokio::time::Instant::from_std(pending.active.configured_deadline);
                    let settled_at = tokio::time::Instant::now();
                    let started_tok = tokio::time::Instant::from_std(pending.active.started_at);
                    if settled_at < end {
                        end += settled_at.saturating_duration_since(due.max(started_tok));
                    }
                    self.truncated_passive_end = Some(end);
                }
                let waited_ms = u64::try_from(pending.active.started_at.elapsed().as_millis())
                    .unwrap_or(u64::MAX);
                let mut passive_end_ms = sample_now().max(base_ms.saturating_add(waited_ms));
                if let Some((_, _, obs_ms)) = pending.last_supervised {
                    passive_end_ms = passive_end_ms.max(obs_ms);
                }
                let terminal = !matches!(
                    leg1.status,
                    VenueOrderStatus::UncertainTimeout | VenueOrderStatus::Resting
                );
                if terminal || (!pending.had_initial_order_id && leg1.exchange_order_id.is_some()) {
                    self.journal_terminal(&leg1, passive_end_ms)?;
                }
                self.route.candidate = pending.route_candidate;
                let finish_now = || sample_now().max(passive_end_ms);
                if self.audit().requires_cross_stablecoin_peg
                    && pending.finish_ctx.decision_fx.is_some()
                    && !matches!(
                        self.cfg
                            .resolve_fx(true, pending.finish_ctx.decision_fx, passive_end_ms),
                        Ok(fx) if !fx.parity_fallback
                    )
                {
                    pending.finish_ctx.decision_fx = None;
                }
                let preempted = pending.preempted_for_imminent_funding;
                let preempted_rot = pending.preempted_for_cap_rotation;
                let out = self
                    .finish_paired_after_leg1(
                        pending.finish_ctx,
                        Ok(leg1),
                        pending.last_supervised,
                        &finish_now,
                        live_fx_sample,
                    )
                    .await?;
                if matches!(out, PairStepOutcome::PairedExecuted { kind: "exit", .. }) {
                    self.metrics.executed_exits += 1;
                }
                if preempted && matches!(out, PairStepOutcome::Hold { .. }) {
                    return Ok(PairStepOutcome::Hold {
                        reason: "alo_imminent_funding_ioc".to_owned(),
                    });
                }
                if force_cancel_reason != Some("alo_shutdown_drain")
                    && let Some(rot_ov) = preempted_rot
                    && matches!(out, PairStepOutcome::Hold { .. })
                {
                    self.pending_rotation_exit_override = Some(rot_ov);
                    return Ok(PairStepOutcome::Hold {
                        reason: "alo_cap_rotation_ioc".to_owned(),
                    });
                }
                Ok(out)
            }
            Err(err) => {
                self.route.candidate = pending.route_candidate;
                self.finish_paired_after_leg1(
                    pending.finish_ctx,
                    Err(err),
                    pending.last_supervised,
                    &sample_now,
                    live_fx_sample,
                )
                .await
            }
        }
    }
}

/// Execute ONE strictly non-blocking supervision step (zero `tokio::time::sleep`).
pub async fn poll_passive_exit_once<F: VenuePort, S: VenuePort>(
    state: &mut ActivePassiveExit,
    first_port: &F,
    second_port: &S,
    now_ms: u64,
    now_mono: Instant,
) -> Result<PassiveStepResult> {
    let mut noop = |_: u64, _: NormalizedLegBook| {};
    poll_passive_exit_once_observed(
        state,
        first_port,
        second_port,
        now_ms,
        now_mono,
        None,
        None,
        &mut noop,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn poll_passive_exit_once_observed<F: VenuePort, S: VenuePort>(
    state: &mut ActivePassiveExit,
    first_port: &F,
    second_port: &S,
    now_ms: u64,
    now_mono: Instant,
    force_cancel_reason: Option<&'static str>,
    cancel_deadline_cap: Option<Instant>,
    on_second_book: &mut impl FnMut(u64, NormalizedLegBook),
) -> Result<PassiveStepResult> {
    if state.progress.status != VenueOrderStatus::Resting {
        return Ok(PassiveStepResult::Settled(state.progress.clone()));
    }
    if let Some(update) = first_port
        .try_poll_passive_terminal_fast(&state.req, state.progress.exchange_order_id.as_deref())
        && let Some(term) = observe_passive_receipt(&state.req, &mut state.progress, update)
    {
        return Ok(PassiveStepResult::Settled(term));
    }

    let poll_interval = Duration::from_millis(if first_port.has_fast_terminal_feed() {
        NONBLOCKING_WS_POLL_MS
    } else {
        NONBLOCKING_FAST_WAKE_MS
    });
    let has_fast_book = second_port.has_fast_book_feed();
    state.has_fast_book = has_fast_book;

    match state.phase {
        PassiveExitPhase::Resting => {
            let mut cancel_trigger: Option<&'static str> = force_cancel_reason;
            if cancel_trigger.is_none() && now_mono >= state.deadline {
                cancel_trigger = Some(if state.reconcile_truncated {
                    "alo_reconcile_due"
                } else {
                    "alo_wait_expired"
                });
            }
            if cancel_trigger.is_none()
                && now_mono.saturating_duration_since(state.last_dms_renew_at)
                    >= PASSIVE_DMS_RENEW_INTERVAL
            {
                match first_port.ensure_passive_dms_armed(now_ms).await {
                    Ok(()) => state.last_dms_renew_at = now_mono,
                    Err(_) => cancel_trigger = Some("alo_dms_renew_failed"),
                }
            }
            if cancel_trigger.is_none() {
                let threshold_bp = state.exit_bp - state.cancel_edge_floor_bps;
                let limit_common = match state.first_leg {
                    LegRole::Primary => {
                        state.req.limit_price.checked_mul(state.primary_price_scale)
                    }
                    LegRole::Hedge => Some(state.req.limit_price),
                };
                if let Some(limit_common) = limit_common {
                    // `hedged_leg2_qty == 0` throughout resting supervision, so L2 VWAP must cover
                    // the full unhedged order target `state.req.qty` (never `qty - filled_qty`).
                    if has_fast_book {
                        if let Some(sec_book) = second_port.try_read_fast_book(now_ms) {
                            let allow = hedge_book_allows_exit(
                                &sec_book,
                                state.first_leg,
                                state.primary_price_scale,
                                state.req.is_buy,
                                limit_common,
                                state.req.qty,
                                threshold_bp,
                            );
                            on_second_book(now_ms, sec_book);
                            if !allow {
                                cancel_trigger = Some("alo_edge_below_floor");
                            }
                        } else {
                            cancel_trigger = Some("alo_book_stale");
                        }
                    } else if now_mono >= state.next_rest_book_poll_at {
                        state.next_rest_book_poll_at =
                            now_mono + Duration::from_millis(NONBLOCKING_REST_BOOK_POLL_MS);
                        match second_port.fetch_book(now_ms).await {
                            Ok(sec_book) => {
                                let allow = hedge_book_allows_exit(
                                    &sec_book,
                                    state.first_leg,
                                    state.primary_price_scale,
                                    state.req.is_buy,
                                    limit_common,
                                    state.req.qty,
                                    threshold_bp,
                                );
                                on_second_book(now_ms, sec_book);
                                if !allow {
                                    cancel_trigger = Some("alo_edge_below_floor");
                                }
                            }
                            Err(_) => cancel_trigger = Some("alo_book_fetch_err"),
                        }
                    }
                } else {
                    cancel_trigger = Some("alo_fx_untrusted");
                }
            }

            if let Some(reason) = cancel_trigger {
                state.cancel_reason = Some(reason);
                let canceled_with_oid = state.progress.exchange_order_id.is_some();
                let cancel_ok = first_port
                    .cancel_order(
                        &state.req.client_order_id,
                        state.progress.exchange_order_id.as_deref(),
                    )
                    .await
                    .is_ok();
                let mut cancel_deadline = now_mono + Duration::from_millis(CANCEL_SETTLE_GRACE_MS);
                if let Some(cap) = cancel_deadline_cap {
                    cancel_deadline = cancel_deadline.min(cap);
                }
                state.phase = PassiveExitPhase::Canceling {
                    cancel_deadline,
                    cancel_ok,
                    canceled_with_oid,
                };
                state.next_fast_wake_at =
                    now_mono + Duration::from_millis(NONBLOCKING_FAST_WAKE_MS);
                state.next_poll_at = now_mono + Duration::from_millis(NONBLOCKING_FAST_WAKE_MS);
                if let Some(update) = first_port.try_poll_passive_terminal_fast(
                    &state.req,
                    state.progress.exchange_order_id.as_deref(),
                ) && let Some(term) =
                    observe_passive_receipt(&state.req, &mut state.progress, update)
                {
                    return Ok(PassiveStepResult::Settled(term));
                }
                if let Ok(Some(update)) = first_port
                    .query_passive_terminal_urgent(
                        &state.req,
                        state.progress.exchange_order_id.as_deref(),
                    )
                    .await
                    && let Some(term) =
                        observe_passive_receipt(&state.req, &mut state.progress, update)
                {
                    return Ok(PassiveStepResult::Settled(term));
                }
                if now_mono >= cancel_deadline {
                    return Ok(PassiveStepResult::Settled(VenueOrderResult {
                        status: VenueOrderStatus::UncertainTimeout,
                        reason: Some(format!(
                            "passive_post_cancel_unverified(reason={reason},cancel_ok={cancel_ok})"
                        )),
                        ..state.progress.clone()
                    }));
                }
                return Ok(PassiveStepResult::StillActive {
                    next_wake_at: state.next_wake_at(),
                });
            }

            if now_mono >= state.next_poll_at {
                state.next_poll_at = now_mono + poll_interval;
                if let Ok(Some(update)) = first_port
                    .query_passive_terminal_urgent(
                        &state.req,
                        state.progress.exchange_order_id.as_deref(),
                    )
                    .await
                    && let Some(term) =
                        observe_passive_receipt(&state.req, &mut state.progress, update)
                {
                    return Ok(PassiveStepResult::Settled(term));
                }
            }

            state.next_fast_wake_at = now_mono + Duration::from_millis(NONBLOCKING_FAST_WAKE_MS);
            Ok(PassiveStepResult::StillActive {
                next_wake_at: state.next_wake_at(),
            })
        }
        PassiveExitPhase::Canceling {
            mut cancel_deadline,
            mut cancel_ok,
            mut canceled_with_oid,
        } => {
            if let Some(cap) = cancel_deadline_cap {
                cancel_deadline = cancel_deadline.min(cap);
            }
            if !cancel_ok || (!canceled_with_oid && state.progress.exchange_order_id.is_some()) {
                let has_oid = state.progress.exchange_order_id.is_some();
                if first_port
                    .cancel_order(
                        &state.req.client_order_id,
                        state.progress.exchange_order_id.as_deref(),
                    )
                    .await
                    .is_ok()
                {
                    cancel_ok = true;
                    canceled_with_oid |= has_oid;
                }
            }
            state.phase = PassiveExitPhase::Canceling {
                cancel_deadline,
                cancel_ok,
                canceled_with_oid,
            };
            if let Some(update) = first_port.try_poll_passive_terminal_fast(
                &state.req,
                state.progress.exchange_order_id.as_deref(),
            ) && let Some(term) =
                observe_passive_receipt(&state.req, &mut state.progress, update)
            {
                return Ok(PassiveStepResult::Settled(term));
            }
            if let Ok(Some(update)) = first_port
                .query_passive_terminal_urgent(
                    &state.req,
                    state.progress.exchange_order_id.as_deref(),
                )
                .await
                && let Some(term) = observe_passive_receipt(&state.req, &mut state.progress, update)
            {
                return Ok(PassiveStepResult::Settled(term));
            }
            if now_mono >= cancel_deadline {
                let reason = state
                    .cancel_reason
                    .unwrap_or("passive_cancel_settle_timeout");
                return Ok(PassiveStepResult::Settled(VenueOrderResult {
                    status: VenueOrderStatus::UncertainTimeout,
                    reason: Some(format!(
                        "passive_post_cancel_unverified(reason={reason},cancel_ok={cancel_ok})"
                    )),
                    ..state.progress.clone()
                }));
            }
            state.next_fast_wake_at = now_mono + Duration::from_millis(NONBLOCKING_FAST_WAKE_MS);
            state.next_poll_at = now_mono + Duration::from_millis(NONBLOCKING_FAST_WAKE_MS);
            Ok(PassiveStepResult::StillActive {
                next_wake_at: state.next_wake_at(),
            })
        }
    }
}

/// 4-tier priority ranking for multi-slot portfolios with active non-blocking passive exits:
/// Tier 3 (Unplanned Residual) > Tier 2 (Active Passive Exit) > Tier 1 (Balanced Open) > Tier 0 (Flat Entry).
#[derive(Debug, Default)]
pub struct PassiveExitScheduler {
    slots: Vec<Option<ActivePassiveExit>>,
}

impl PassiveExitScheduler {
    pub fn new(slot_count: usize) -> Self {
        Self {
            slots: vec![None; slot_count],
        }
    }

    pub fn set(&mut self, idx: usize, state: ActivePassiveExit) {
        if idx < self.slots.len() {
            self.slots[idx] = Some(state);
        }
    }

    pub fn get_mut(&mut self, idx: usize) -> Option<&mut ActivePassiveExit> {
        self.slots.get_mut(idx)?.as_mut()
    }

    pub fn clear(&mut self, idx: usize) {
        if let Some(slot) = self.slots.get_mut(idx) {
            *slot = None;
        }
    }

    pub fn is_active(&self, idx: usize) -> bool {
        self.slots.get(idx).is_some_and(Option::is_some)
    }

    pub fn next_wake_at(&self) -> Option<Instant> {
        self.slots
            .iter()
            .filter_map(|s| s.as_ref().map(ActivePassiveExit::next_wake_at))
            .min()
    }

    /// Order slot indices using 4-tier priority so unplanned residuals ALWAYS preempt active
    /// passive exits, which in turn preempt balanced open slots and flat entries.
    pub fn prioritize_indices(
        &self,
        residual_since: &[Option<u64>],
        has_open: &[bool],
        flat_edges_bp: &[f64],
    ) -> Vec<usize> {
        let n = self.slots.len();
        let mut keys: Vec<(u8, u64, f64, usize)> = Vec::with_capacity(n);
        for idx in 0..n {
            if let Some(since) = residual_since.get(idx).copied().flatten() {
                keys.push((3, since, f64::INFINITY, idx));
            } else if self.is_active(idx) {
                keys.push((2, u64::MAX, f64::INFINITY, idx));
            } else if has_open.get(idx).copied().unwrap_or(false) {
                keys.push((1, u64::MAX, f64::INFINITY, idx));
            } else {
                let edge = flat_edges_bp.get(idx).copied().unwrap_or(f64::NEG_INFINITY);
                keys.push((0, u64::MAX, edge, idx));
            }
        }
        keys.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
        });
        keys.into_iter().map(|(_, _, _, idx)| idx).collect()
    }
}

#[cfg(test)]
#[path = "pair_basis_passive_nonblocking_tests.rs"]
mod tests;
