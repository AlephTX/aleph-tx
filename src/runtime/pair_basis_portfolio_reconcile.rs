//! Resumable periodic portfolio account reconciliation with per-sweep venue deduplication and
//! immediate yield on confirmed unplanned residuals.

use super::telemetry::{
    PortfolioTelemetry, looks_like_rate_limit, looks_like_transient_outage, outage_backoff_ms,
    transient_error_backoff_ms,
};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::VenuePort;
use crate::strategy::pair_basis::{
    PairBasisCoordinator, ReconcileReadError, fresh_monotonic_fence,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// True when at least one slot requires authoritative reconcile verification and neither of its
/// venues is still in transient/429 cooldown.
pub(super) fn has_ready_pending_reconcile<P: VenuePort, H: VenuePort>(
    coords: &[PairBasisCoordinator<P, H>],
    telemetry: &PortfolioTelemetry,
    now_ms: u64,
) -> bool {
    coords.iter().any(|c| {
        c.has_pending_position_confirmation()
            && !telemetry.venue_in_cooldown(c.config().primary.venue.as_str(), now_ms)
            && !telemetry.venue_in_cooldown(c.config().hedge.venue.as_str(), now_ms)
    })
}

pub(super) fn has_confirmed_residual<P: VenuePort, H: VenuePort>(
    coords: &[PairBasisCoordinator<P, H>],
) -> bool {
    coords
        .iter()
        .any(|c| c.confirmed_unplanned_residual_since_ms().is_some())
}

pub(super) fn clear_retry_backoff_for_confirmed_residuals<P: VenuePort, H: VenuePort>(
    coords: &[PairBasisCoordinator<P, H>],
    slot_retry_after_ms: &mut [u64],
) {
    for (coord, retry_after) in coords.iter().zip(slot_retry_after_ms.iter_mut()) {
        if coord.confirmed_unplanned_residual_since_ms().is_some() {
            *retry_after = 0;
        }
    }
}

/// Group venues that share a single upstream API outage domain (all Hyperliquid DEXs share
/// `api.hyperliquid.xyz`) so staggered cooldown expiries across `hyperliquid`/`trade_xyz`/
/// `entropy` cannot double-count a single gateway outage and burn the 14-strike budget early.
pub(super) fn outage_domain(venue: &'static str) -> &'static str {
    match venue {
        "hyperliquid" | "trade_xyz" | "entropy" => "hyperliquid_family",
        other => other,
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct DomainReconcileStreak {
    pub(super) total: u32,
    pub(super) hard: u32,
    pub(super) next_transient_count_after_ms: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct ReconcileErrorStreak {
    pub(super) domains: BTreeMap<&'static str, DomainReconcileStreak>,
}

impl ReconcileErrorStreak {
    pub(super) fn max_total(&self) -> u32 {
        self.domains.values().map(|d| d.total).max().unwrap_or(0)
    }

    pub(super) fn max_hard(&self) -> u32 {
        self.domains.values().map(|d| d.hard).max().unwrap_or(0)
    }

    #[cfg(test)]
    pub(super) fn is_clear(&self) -> bool {
        self.domains.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReconcileFailureLimits {
    pub(super) hard: u32,
    pub(super) transient: u32,
}

impl ReconcileFailureLimits {
    pub(super) const fn new(hard: u32, transient: u32) -> Self {
        Self {
            hard,
            transient: if transient < hard { hard } else { transient },
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_completed_reconcile_step<P: VenuePort, H: VenuePort>(
    portfolio_id: &str,
    step: ReconcileSweepStep,
    coords: &[PairBasisCoordinator<P, H>],
    telemetry: &mut PortfolioTelemetry,
    portfolio_daily_loss: &mut DailyLossGuard,
    consecutive_reconcile_err: &mut u32,
    extra_backoff_ms: &mut u64,
    rec_now: u64,
    max_consecutive_reconcile_failures: u32,
) -> Result<bool, String> {
    let mut streak = ReconcileErrorStreak::default();
    if *consecutive_reconcile_err > 0 {
        for &domain in step.failed_domains.keys() {
            streak.domains.insert(
                domain,
                DomainReconcileStreak {
                    total: *consecutive_reconcile_err,
                    hard: 0,
                    next_transient_count_after_ms: 0,
                },
            );
        }
        if streak.domains.is_empty() {
            streak.domains.insert(
                "hyperliquid_family",
                DomainReconcileStreak {
                    total: *consecutive_reconcile_err,
                    hard: 0,
                    next_transient_count_after_ms: 0,
                },
            );
        }
    }
    let res = handle_completed_reconcile_step_with_limits(
        portfolio_id,
        step,
        coords,
        telemetry,
        portfolio_daily_loss,
        &mut streak,
        extra_backoff_ms,
        rec_now,
        ReconcileFailureLimits::new(
            max_consecutive_reconcile_failures,
            max_consecutive_reconcile_failures,
        ),
    );
    *consecutive_reconcile_err = streak.max_total();
    res
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_completed_reconcile_step_with_limits<P: VenuePort, H: VenuePort>(
    portfolio_id: &str,
    step: ReconcileSweepStep,
    coords: &[PairBasisCoordinator<P, H>],
    telemetry: &mut PortfolioTelemetry,
    portfolio_daily_loss: &mut DailyLossGuard,
    reconcile_err_streak: &mut ReconcileErrorStreak,
    extra_backoff_ms: &mut u64,
    rec_now: u64,
    limits: ReconcileFailureLimits,
) -> Result<bool, String> {
    // Clear any domain whose slots have all cleanly reconciled (zero pending slots on that domain).
    reconcile_err_streak.domains.retain(|&domain, _| {
        step.failed_domains.contains_key(domain)
            || coords.iter().any(|c| {
                c.has_pending_position_confirmation()
                    && (outage_domain(c.config().primary.venue.as_str()) == domain
                        || outage_domain(c.config().hedge.venue.as_str()) == domain)
            })
    });

    if let Some(err_str) = step.first_err {
        let mut worst_domain_total = 0_u32;
        for (&domain, &saw_hard) in &step.failed_domains {
            let entry = reconcile_err_streak.domains.entry(domain).or_default();
            if saw_hard {
                entry.total = entry.total.saturating_add(1);
                entry.hard = entry.hard.saturating_add(1);
            } else if rec_now >= entry.next_transient_count_after_ms {
                entry.total = entry.total.saturating_add(1);
                let bo = outage_backoff_ms(entry.total);
                entry.next_transient_count_after_ms = rec_now.saturating_add(bo);
            }
            worst_domain_total = worst_domain_total.max(entry.total);
        }
        if step.failed_domains.is_empty() {
            let entry = reconcile_err_streak.domains.entry("unknown").or_default();
            entry.total = entry.total.saturating_add(1);
            if !step.transient_outage {
                entry.hard = entry.hard.saturating_add(1);
            }
            worst_domain_total = entry.total;
        }
        if !telemetry.any_slot_uncooled(coords, rec_now) {
            let bo = if step.transient_outage {
                outage_backoff_ms(worst_domain_total)
            } else {
                transient_error_backoff_ms(worst_domain_total, step.rate_limited)
            };
            *extra_backoff_ms = (*extra_backoff_ms).max(bo);
        }
        let max_total = reconcile_err_streak.max_total();
        let max_hard = reconcile_err_streak.max_hard();
        tracing::warn!(
            portfolio_id,
            consecutive_reconcile_err = max_total,
            consecutive_hard_reconcile_err = max_hard,
            transient_outage = step.transient_outage,
            rate_limited = step.rate_limited,
            backoff_ms = *extra_backoff_ms,
            error = %err_str,
            "pair_basis_portfolio reconcile error"
        );
        if reconcile_err_streak
            .domains
            .values()
            .any(|d| d.hard >= limits.hard || d.total >= limits.transient)
        {
            return Err(format!("reconcile_halt:{err_str}"));
        }
        return Ok(false);
    }
    if !coords
        .iter()
        .any(PairBasisCoordinator::has_pending_position_confirmation)
    {
        reconcile_err_streak.domains.clear();
    }
    if let Err(err) =
        portfolio_daily_loss.check(telemetry.total_equity_usd(), utc_day_from_ms(rec_now))
    {
        telemetry.set_daily_loss_snapshot(portfolio_daily_loss.snapshot());
        telemetry.set_portfolio_halted(true);
        telemetry.emit_snapshot_now(coords);
        return Err(format!("portfolio_daily_loss_halt:{err}"));
    }
    telemetry.set_daily_loss_snapshot(portfolio_daily_loss.snapshot());
    Ok(step.queried_any && (step.resumed || step.pending_only))
}

#[derive(Debug)]
pub(super) struct ReconcileLoopTick {
    pub(super) urgent_imbalance: bool,
    pub(super) resumed_clean_completion: bool,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_reconcile_if_due<P, H, F, S>(
    portfolio_id: &str,
    reconcile_sweep: &mut ReconcileSweepState,
    coords: &mut [PairBasisCoordinator<P, H>],
    telemetry: &mut PortfolioTelemetry,
    portfolio_daily_loss: &mut DailyLossGuard,
    slot_retry_after_ms: &mut [u64],
    last_reconcile: &mut Instant,
    reconcile_interval_ms: u64,
    consecutive_reconcile_err: &mut u32,
    extra_backoff_ms: &mut u64,
    max_consecutive_reconcile_failures: u32,
    sample_now: F,
    should_stop: S,
) -> Result<ReconcileLoopTick, String>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut() -> u64,
    S: FnMut() -> bool,
{
    let mut streak = ReconcileErrorStreak::default();
    if *consecutive_reconcile_err > 0 {
        for c in coords.iter() {
            if c.has_pending_position_confirmation() {
                streak.domains.insert(
                    outage_domain(c.config().primary.venue.as_str()),
                    DomainReconcileStreak {
                        total: *consecutive_reconcile_err,
                        hard: 0,
                        next_transient_count_after_ms: 0,
                    },
                );
            }
        }
    }
    let res = run_reconcile_if_due_with_limits(
        portfolio_id,
        reconcile_sweep,
        coords,
        telemetry,
        portfolio_daily_loss,
        slot_retry_after_ms,
        last_reconcile,
        reconcile_interval_ms,
        &mut streak,
        extra_backoff_ms,
        ReconcileFailureLimits::new(
            max_consecutive_reconcile_failures,
            max_consecutive_reconcile_failures,
        ),
        sample_now,
        should_stop,
    )
    .await;
    *consecutive_reconcile_err = streak.max_total();
    res
}

// Keep the nominal cadence even when a cancellation or account read overruns
// a checkpoint. Missed periods coalesce into one sweep, never a catch-up burst.
pub(crate) fn completed_period_anchor(
    last: Instant,
    interval_ms: u64,
    completed: Instant,
) -> Instant {
    if interval_ms == 0 {
        return completed;
    }
    let elapsed = completed.saturating_duration_since(last).as_millis();
    let elapsed_ms = u64::try_from(elapsed).unwrap_or(u64::MAX);
    last + Duration::from_millis(elapsed_ms - elapsed_ms % interval_ms)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_reconcile_if_due_with_limits<P, H, F, S>(
    portfolio_id: &str,
    reconcile_sweep: &mut ReconcileSweepState,
    coords: &mut [PairBasisCoordinator<P, H>],
    telemetry: &mut PortfolioTelemetry,
    portfolio_daily_loss: &mut DailyLossGuard,
    slot_retry_after_ms: &mut [u64],
    last_reconcile: &mut Instant,
    reconcile_interval_ms: u64,
    reconcile_err_streak: &mut ReconcileErrorStreak,
    extra_backoff_ms: &mut u64,
    limits: ReconcileFailureLimits,
    mut sample_now: F,
    should_stop: S,
) -> Result<ReconcileLoopTick, String>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut() -> u64,
    S: FnMut() -> bool,
{
    let active = reconcile_sweep.is_active();
    let full_due = last_reconcile.elapsed() >= Duration::from_millis(reconcile_interval_ms);
    let held_due = !active && reconcile_sweep.take_held_checkpoint(Instant::now(), full_due);
    let ready_pending = !active && has_ready_pending_reconcile(coords, telemetry, sample_now());
    if !(active || full_due || ready_pending || held_due) {
        return Ok(ReconcileLoopTick {
            urgent_imbalance: false,
            resumed_clean_completion: false,
        });
    }
    let started = Instant::now();
    let overdue = started
        .saturating_duration_since(*last_reconcile)
        .saturating_sub(Duration::from_millis(reconcile_interval_ms));
    let step = if active || full_due {
        reconcile_sweep
            .advance(coords, telemetry, &mut sample_now, should_stop)
            .await
    } else if held_due {
        reconcile_sweep
            .advance_held(coords, telemetry, &mut sample_now, should_stop)
            .await
    } else {
        reconcile_sweep
            .advance_pending(coords, telemetry, &mut sample_now, should_stop)
            .await
    };
    tracing::debug!(
        portfolio_id,
        active,
        full_due,
        held_due,
        ready_pending,
        overdue_ms = overdue.as_millis() as u64,
        elapsed_us = started.elapsed().as_micros() as u64,
        completed = step.completed,
        urgent = step.urgent_imbalance,
        "pair_basis_reconcile_timing"
    );
    let urgent_imbalance = step.urgent_imbalance;
    if urgent_imbalance {
        clear_retry_backoff_for_confirmed_residuals(coords, slot_retry_after_ms);
    }
    if step.halted || coords.iter().any(PairBasisCoordinator::is_halted) {
        let err_str = step
            .first_err
            .unwrap_or_else(|| "coordinator_halted_during_reconcile".to_owned());
        return Err(format!("reconcile_halt:{err_str}"));
    }
    let mut resumed_clean_completion = false;
    if step.completed {
        if !step.pending_only {
            *last_reconcile =
                completed_period_anchor(*last_reconcile, reconcile_interval_ms, Instant::now());
        }
        let queried_any = step.queried_any;
        let had_err = step.first_err.is_some();
        let rec_now = sample_now();
        let handled = handle_completed_reconcile_step_with_limits(
            portfolio_id,
            step,
            coords,
            telemetry,
            portfolio_daily_loss,
            reconcile_err_streak,
            extra_backoff_ms,
            rec_now,
            limits,
        )?;
        resumed_clean_completion = handled || (ready_pending && queried_any && !had_err);
    }
    Ok(ReconcileLoopTick {
        urgent_imbalance,
        resumed_clean_completion,
    })
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SweepScope {
    #[default]
    Full,
    Pending,
    HeldOrPending,
}

/// Persistent sweep progress held across ticks of the portfolio loop.
///
/// When slot `i` confirms an unplanned residual, [`Self::advance`] immediately yields execution so
/// the priority loop dispatches `EmergencyReduceLeg` within the `200 ms` ADL SLA while keeping
/// [`Self::is_active`] true (`next_slot_idx = Some(i + 1)`). Until the sweep finishes visiting all
/// trailing slots `i + 1..N`:
/// - All new entries/scale-ins remain blocked at both decision and pre-send guard time.
/// - Resuming picks up directly at `next_slot_idx` without re-querying already-reconciled slots.
/// - Failed venues stay deduplicated across the entire sweep.
#[derive(Debug, Default)]
pub(super) struct ReconcileSweepState {
    next_slot_idx: Option<usize>,
    scope: SweepScope,
    held_checkpoint: Option<Instant>,
    // A fresh second phase is coalesced across all held slots, not per market.
    // Preserve it across urgent yields. Failed venues remain blocked in both phases.
    need_recheck: bool,
    rechecking: bool,
    queried_any: bool,
    failed_venues: BTreeSet<&'static str>,
    failed_domains: BTreeMap<&'static str, bool>,
    first_err: Option<String>,
    rate_limited: bool,
    hard_err: bool,
    last_verify_fence: Option<Instant>,
}

#[derive(Debug)]
pub(super) struct ReconcileSweepStep {
    pub(super) resumed: bool,
    pub(super) pending_only: bool,
    pub(super) queried_any: bool,
    pub(super) completed: bool,
    pub(super) urgent_imbalance: bool,
    pub(super) first_err: Option<String>,
    pub(super) rate_limited: bool,
    pub(super) transient_outage: bool,
    pub(super) failed_domains: BTreeMap<&'static str, bool>,
    pub(super) halted: bool,
}

impl ReconcileSweepState {
    // An early cancellation moves the original account read forward. Preserve
    // coverage of the shortened interval, once per *regular* checkpoint. Neither
    // this follow-up nor a cooldown retry can schedule another one.
    pub(super) fn record_passive_end(
        &mut self,
        end: Option<Instant>,
        due: Instant,
        last: Instant,
        interval: Duration,
    ) {
        if let Some(end) = end
            && last.checked_add(interval) == Some(due)
            && due.checked_add(interval).is_some_and(|next| end < next)
        {
            self.held_checkpoint = Some(end);
        }
    }

    pub(super) fn checkpoint_at(&self, ordinary: Instant) -> Instant {
        self.held_checkpoint
            .map_or(ordinary, |held| held.min(ordinary))
    }

    pub(super) fn take_held_checkpoint(&mut self, now: Instant, full_due: bool) -> bool {
        if self.held_checkpoint.is_some_and(|due| due <= now) {
            self.held_checkpoint = None;
            return !full_due;
        }
        false
    }

    pub(super) fn with_initial_fence(fence: Instant) -> Self {
        Self {
            last_verify_fence: Some(fence),
            ..Self::default()
        }
    }

    pub(super) fn is_active(&self) -> bool {
        self.next_slot_idx.is_some()
    }

    pub(super) fn last_verify_fence(&self) -> Option<Instant> {
        self.last_verify_fence
    }

    #[cfg(test)]
    pub(super) fn next_slot_idx(&self) -> Option<usize> {
        self.next_slot_idx
    }

    /// Start a new full sweep (if idle) or resume an interrupted sweep from `next_slot_idx`,
    /// yielding immediately when any slot confirms an unplanned residual or halts, or when
    /// `should_stop()` fires.
    pub(super) async fn advance<P, H, F, S>(
        &mut self,
        coords: &mut [PairBasisCoordinator<P, H>],
        telemetry: &mut PortfolioTelemetry,
        sample_now: F,
        should_stop: S,
    ) -> ReconcileSweepStep
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut() -> u64,
        S: FnMut() -> bool,
    {
        self.advance_inner(coords, telemetry, sample_now, should_stop, SweepScope::Full)
            .await
    }

    /// Start a targeted post-cooldown recovery sweep visiting only uncooled slots marked pending
    /// reconcile verification, or resume an already-active sweep from `next_slot_idx`.
    pub(super) async fn advance_pending<P, H, F, S>(
        &mut self,
        coords: &mut [PairBasisCoordinator<P, H>],
        telemetry: &mut PortfolioTelemetry,
        sample_now: F,
        should_stop: S,
    ) -> ReconcileSweepStep
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut() -> u64,
        S: FnMut() -> bool,
    {
        self.advance_inner(
            coords,
            telemetry,
            sample_now,
            should_stop,
            SweepScope::Pending,
        )
        .await
    }

    pub(super) async fn advance_held<P: VenuePort, H: VenuePort>(
        &mut self,
        coords: &mut [PairBasisCoordinator<P, H>],
        telemetry: &mut PortfolioTelemetry,
        sample_now: impl FnMut() -> u64,
        should_stop: impl FnMut() -> bool,
    ) -> ReconcileSweepStep {
        self.advance_inner(
            coords,
            telemetry,
            sample_now,
            should_stop,
            SweepScope::HeldOrPending,
        )
        .await
    }

    async fn advance_inner<P, H, F, S>(
        &mut self,
        coords: &mut [PairBasisCoordinator<P, H>],
        telemetry: &mut PortfolioTelemetry,
        mut sample_now: F,
        mut should_stop: S,
        scope: SweepScope,
    ) -> ReconcileSweepStep
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut() -> u64,
        S: FnMut() -> bool,
    {
        let resumed = self.next_slot_idx.is_some();
        let mut idx = if let Some(next) = self.next_slot_idx {
            next
        } else {
            *self = Self {
                scope,
                held_checkpoint: self.held_checkpoint,
                last_verify_fence: self.last_verify_fence,
                ..Self::default()
            };
            0
        };
        let mut urgent_imbalance = false;
        let mut halted = false;
        let mut sweep_verify_fence = fresh_monotonic_fence(self.last_verify_fence);

        loop {
            if idx == coords.len() {
                if !self.need_recheck {
                    break;
                }
                self.rechecking = true;
                self.need_recheck = false;
                idx = 0;
                sweep_verify_fence = fresh_monotonic_fence(Some(sweep_verify_fence));
            }
            if should_stop() {
                break;
            }
            let in_scope = match self.scope {
                SweepScope::Full => true,
                SweepScope::Pending => false,
                SweepScope::HeldOrPending => coords[idx].has_open_position(),
            };
            if (!in_scope || self.rechecking) && !coords[idx].has_pending_position_confirmation() {
                idx += 1;
                continue;
            }
            let (pv, hv) = (
                coords[idx].config().primary.venue.as_str(),
                coords[idx].config().hedge.venue.as_str(),
            );
            if self.failed_venues.contains(pv) || self.failed_venues.contains(hv) {
                coords[idx].mark_reconcile_unverified();
                idx += 1;
                continue;
            }
            let check_now = sample_now();
            if telemetry.venue_in_cooldown(pv, check_now)
                || telemetry.venue_in_cooldown(hv, check_now)
            {
                coords[idx].mark_reconcile_unverified();
                idx += 1;
                continue;
            }
            self.queried_any = true;
            let res = coords[idx]
                .reconcile_account_round(&mut sample_now, &mut sweep_verify_fence, !self.rechecking)
                .await;
            let cur = idx;
            idx += 1;
            match res {
                Ok((p_acct, h_acct)) => {
                    if coords[cur].has_pending_position_confirmation() {
                        self.need_recheck = true;
                        continue;
                    }
                    let slot_now = sample_now();
                    telemetry.record_venue_account(pv, &p_acct);
                    telemetry.record_venue_account(hv, &h_acct);
                    telemetry.maybe_clear_slot_unpriced_reserve(&mut coords[cur]);
                    telemetry.record_venue_healthy(pv, slot_now);
                    telemetry.record_venue_healthy(hv, slot_now);
                    if coords[cur]
                        .confirmed_unplanned_residual_since_ms()
                        .is_some()
                    {
                        urgent_imbalance = true;
                        break;
                    }
                }
                Err(err) => {
                    let slot_now = sample_now();
                    let detail = format!("{err:#}");
                    // Attribute each read separately. A 429 on one leg must
                    // neither vanish behind the other nor mask its hard error.
                    // Pair-level validation failures still implicate both legs.
                    let failures = err
                        .downcast_ref::<ReconcileReadError>()
                        .map_or([Some(detail.as_str()); 2], |e| {
                            e.legs.each_ref().map(Option::as_deref)
                        });
                    for (v, failure) in [pv, hv].into_iter().zip(failures) {
                        let Some(failure) = failure else {
                            continue;
                        };
                        let rl = looks_like_rate_limit(failure);
                        let outage = rl || looks_like_transient_outage(failure);
                        self.rate_limited |= rl;
                        self.hard_err |= !outage;
                        telemetry.record_venue_error(v, outage, rl, slot_now);
                        self.failed_venues.insert(v);
                        let dom = self.failed_domains.entry(outage_domain(v)).or_insert(false);
                        *dom |= !outage;
                    }
                    if self.first_err.is_none() {
                        self.first_err = Some(format!("{}:{detail}", coords[cur].config().pair_id));
                    }
                    if coords[cur].is_halted() {
                        halted = true;
                        break;
                    }
                }
            }
        }

        telemetry.clear_reconciled_unpriced_reserves(coords);

        // A sibling failure can occur before or after a slot's first read.
        // Its cooldown may expire during a yield, but the interrupted sweep
        // still has a failed domain. Never carry those first reads into stop.
        if !self.failed_domains.is_empty() {
            for coord in coords.iter_mut() {
                let cfg = coord.config();
                if [cfg.primary.venue, cfg.hedge.venue]
                    .into_iter()
                    .any(|v| self.failed_domains.contains_key(outage_domain(v.as_str())))
                {
                    coord.discard_deferred_held_read();
                }
            }
        }
        self.last_verify_fence = Some(sweep_verify_fence);
        let completed = !halted && idx >= coords.len() && !self.need_recheck;
        self.next_slot_idx = (!completed).then_some(idx);
        ReconcileSweepStep {
            resumed,
            pending_only: self.scope != SweepScope::Full,
            queried_any: self.queried_any,
            completed,
            urgent_imbalance,
            transient_outage: self.first_err.is_some() && !self.hard_err,
            rate_limited: self.rate_limited,
            halted,
            first_err: if completed {
                self.first_err.take()
            } else {
                self.first_err.clone()
            },
            failed_domains: if completed {
                std::mem::take(&mut self.failed_domains)
            } else {
                self.failed_domains.clone()
            },
        }
    }
}

#[path = "pair_basis_portfolio_shutdown.rs"]
mod shutdown;
pub(super) use shutdown::shutdown_and_verify_portfolio_observed;
#[cfg(test)]
pub(super) use shutdown::shutdown_and_verify_portfolio_since;
pub(in crate::runtime) use shutdown::verify_single_after_shutdown;
#[cfg(test)]
pub(super) use shutdown::{disarm_passive_dms, shutdown_and_verify_portfolio};

/// One-shot helper for unit tests calling a single sweep pass at fixed timestamp `rec_now`.
#[cfg(test)]
pub(super) async fn reconcile_portfolio_sweep<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    telemetry: &mut PortfolioTelemetry,
    rec_now: u64,
) -> (Option<String>, bool) {
    let (err, rl, _) = reconcile_portfolio_sweep_sampled(coords, telemetry, || rec_now).await;
    (err, rl)
}

/// One-shot live-clock reconcile sweep returning `(first_err, rate_limited, urgent_imbalance)`.
#[cfg(test)]
pub(super) async fn reconcile_portfolio_sweep_sampled<P, H, F>(
    coords: &mut [PairBasisCoordinator<P, H>],
    telemetry: &mut PortfolioTelemetry,
    sample_now: F,
) -> (Option<String>, bool, bool)
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut() -> u64,
{
    let mut state = ReconcileSweepState::default();
    let step = state.advance(coords, telemetry, sample_now, || false).await;
    (step.first_err, step.rate_limited, step.urgent_imbalance)
}
