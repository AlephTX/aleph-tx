//! Resumable periodic portfolio account reconciliation with per-sweep venue deduplication and
//! immediate yield on confirmed unplanned residuals.

use super::PortfolioLiveSlotReport;
use super::telemetry::{
    PortfolioTelemetry, looks_like_rate_limit, looks_like_transient_outage, outage_backoff_ms,
    transient_error_backoff_ms,
};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::VenuePort;
use crate::strategy::pair_basis::{PairBasisCoordinator, fresh_monotonic_fence};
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
    let ready_pending = !active && has_ready_pending_reconcile(coords, telemetry, sample_now());
    if !(active || full_due || ready_pending) {
        return Ok(ReconcileLoopTick {
            urgent_imbalance: false,
            resumed_clean_completion: false,
        });
    }
    let step = if active || full_due {
        reconcile_sweep
            .advance(coords, telemetry, &mut sample_now, should_stop)
            .await
    } else {
        reconcile_sweep
            .advance_pending(coords, telemetry, &mut sample_now, should_stop)
            .await
    };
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
            *last_reconcile = Instant::now();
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
    pending_only: bool,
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
        self.advance_inner(coords, telemetry, sample_now, should_stop, false)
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
        self.advance_inner(coords, telemetry, sample_now, should_stop, true)
            .await
    }

    async fn advance_inner<P, H, F, S>(
        &mut self,
        coords: &mut [PairBasisCoordinator<P, H>],
        telemetry: &mut PortfolioTelemetry,
        mut sample_now: F,
        mut should_stop: S,
        start_pending_only: bool,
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
            self.pending_only = start_pending_only;
            self.queried_any = false;
            self.failed_venues.clear();
            self.failed_domains.clear();
            self.first_err = None;
            self.rate_limited = false;
            self.hard_err = false;
            0
        };
        let mut urgent_imbalance = false;
        let mut halted = false;
        let mut sweep_verify_fence = fresh_monotonic_fence(self.last_verify_fence);

        while idx < coords.len() {
            if should_stop() {
                break;
            }
            if self.pending_only && !coords[idx].has_pending_position_confirmation() {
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
                .reconcile_from_venues_sampled_with_fence(&mut sample_now, &mut sweep_verify_fence)
                .await;
            let cur = idx;
            idx += 1;
            match res {
                Ok((p_acct, h_acct)) => {
                    let slot_now = sample_now();
                    telemetry.record_venue_account(pv, &p_acct);
                    telemetry.record_venue_account(hv, &h_acct);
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
                    let lower = detail.to_ascii_lowercase();
                    let is_hard = !looks_like_transient_outage(&lower);
                    self.rate_limited |= looks_like_rate_limit(&lower);
                    self.hard_err |= is_hard;
                    let _ = telemetry.record_pair_error(pv, hv, &detail, slot_now);
                    let p_hit = lower.contains(pv) || lower.contains("primary");
                    let h_hit = lower.contains(hv) || lower.contains("hedge");
                    let implicated: &[&'static str] = match (p_hit, h_hit) {
                        (true, false) => &[pv],
                        (false, true) => &[hv],
                        _ => &[pv, hv],
                    };
                    for &v in implicated {
                        self.failed_venues.insert(v);
                        let dom = self.failed_domains.entry(outage_domain(v)).or_insert(false);
                        *dom |= is_hard;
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

        self.last_verify_fence = Some(sweep_verify_fence);
        let completed = !halted && idx >= coords.len();
        if completed {
            self.next_slot_idx = None;
            let pending_only = std::mem::take(&mut self.pending_only);
            let queried_any = std::mem::take(&mut self.queried_any);
            self.failed_venues.clear();
            let failed_domains = std::mem::take(&mut self.failed_domains);
            let first_err = self.first_err.take();
            let hard_err = std::mem::take(&mut self.hard_err);
            ReconcileSweepStep {
                resumed,
                pending_only,
                queried_any,
                completed: true,
                urgent_imbalance,
                transient_outage: first_err.is_some() && !hard_err,
                first_err,
                rate_limited: std::mem::take(&mut self.rate_limited),
                failed_domains,
                halted: false,
            }
        } else {
            self.next_slot_idx = Some(idx);
            ReconcileSweepStep {
                resumed,
                pending_only: self.pending_only,
                queried_any: self.queried_any,
                completed: false,
                urgent_imbalance,
                transient_outage: self.first_err.is_some() && !self.hard_err,
                first_err: self.first_err.clone(),
                rate_limited: self.rate_limited,
                failed_domains: self.failed_domains.clone(),
                halted,
            }
        }
    }
}

/// Two-phase shared-fence coalesced portfolio shutdown flatten + strict verification.
///
/// Shares one `cancel_fence` and one strictly-later `acct_fence` across all `N` slots so
/// 38-pair live shutdown issues ~10 coalesced HTTP calls when flat (~20 when flattening open
/// slots) instead of ~255–400 sequential uncached HTTP requests.
pub(super) async fn shutdown_and_verify_portfolio<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    prev_verify_fence: Option<Instant>,
    now_ms: impl Fn() -> u64,
) -> (Vec<PortfolioLiveSlotReport>, Vec<String>) {
    let cancel_fence = fresh_monotonic_fence(prev_verify_fence);
    let mut cancels = Vec::with_capacity(coords.len());
    for c in coords.iter() {
        cancels.push(
            c.cancel_orders_for_shutdown(now_ms(), Some(cancel_fence))
                .await,
        );
    }
    let acct_fence = fresh_monotonic_fence(Some(cancel_fence));
    let mut accts = Vec::with_capacity(coords.len());
    for c in coords.iter() {
        accts.push(
            c.fetch_accounts_for_shutdown(now_ms(), Some(acct_fence))
                .await,
        );
    }
    let mut any_flatten_dispatched = false;
    for (idx, c) in coords.iter_mut().enumerate() {
        let (dispatched, res) = c
            .flatten_prepared_for_shutdown(now_ms(), &cancels[idx], &accts[idx])
            .await;
        any_flatten_dispatched |= dispatched;
        if let Err(err) = res {
            tracing::warn!(
                pair_id = %c.config().pair_id,
                error = %err,
                "pair_basis_portfolio shutdown flatten error; proceeding to fail-closed verification"
            );
        }
    }
    let (verify_cancels, verify_accts) = if any_flatten_dispatched {
        let final_cancel_fence = fresh_monotonic_fence(Some(acct_fence));
        let mut fc = Vec::with_capacity(coords.len());
        for c in coords.iter() {
            fc.push(
                c.cancel_orders_for_shutdown(now_ms(), Some(final_cancel_fence))
                    .await,
            );
        }
        let final_verify_fence = fresh_monotonic_fence(Some(final_cancel_fence));
        let mut fa = Vec::with_capacity(coords.len());
        for c in coords.iter() {
            fa.push(
                c.fetch_accounts_for_shutdown(now_ms(), Some(final_verify_fence))
                    .await,
            );
        }
        (fc, fa)
    } else {
        (cancels, accts)
    };
    let mut unverified_errs = Vec::new();
    let mut slot_reports = Vec::with_capacity(coords.len());
    for ((c, slot_cancels), slot_accts) in coords.iter_mut().zip(verify_cancels).zip(verify_accts) {
        let res = c.finalize_clean_shutdown_verification(now_ms(), slot_cancels, slot_accts);
        if let Err(err) = &res {
            unverified_errs.push(format!("{}: {err}", c.config().pair_id));
        }
        slot_reports.push(PortfolioLiveSlotReport {
            pair_id: c.config().pair_id.clone(),
            final_primary_position: c.core().inv_primary().to_string(),
            final_hedge_position: c.core().inv_hedge().to_string(),
            clean_shutdown_verified: res.is_ok(),
            metrics: c.metrics().clone(),
        });
    }
    (slot_reports, unverified_errs)
}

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
