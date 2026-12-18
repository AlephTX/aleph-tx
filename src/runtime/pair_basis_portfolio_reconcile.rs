//! Resumable periodic portfolio account reconciliation with per-sweep venue deduplication and
//! immediate yield on confirmed unplanned residuals.

use super::telemetry::{PortfolioTelemetry, looks_like_rate_limit, transient_error_backoff_ms};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::VenuePort;
use crate::strategy::pair_basis::PairBasisCoordinator;
use std::collections::BTreeSet;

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
    if let Some(err_str) = step.first_err {
        *consecutive_reconcile_err = consecutive_reconcile_err.saturating_add(1);
        if !telemetry.any_slot_uncooled(coords, rec_now) {
            *extra_backoff_ms = (*extra_backoff_ms).max(transient_error_backoff_ms(
                *consecutive_reconcile_err,
                step.rate_limited,
            ));
        }
        tracing::warn!(
            portfolio_id,
            consecutive_reconcile_err = *consecutive_reconcile_err,
            rate_limited = step.rate_limited,
            backoff_ms = *extra_backoff_ms,
            error = %err_str,
            "pair_basis_portfolio reconcile error"
        );
        if *consecutive_reconcile_err >= max_consecutive_reconcile_failures {
            return Err(format!("reconcile_halt:{err_str}"));
        }
        return Ok(false);
    }
    *consecutive_reconcile_err = 0;
    if let Err(err) =
        portfolio_daily_loss.check(telemetry.total_equity_usd(), utc_day_from_ms(rec_now))
    {
        telemetry.set_daily_loss_snapshot(portfolio_daily_loss.snapshot());
        telemetry.set_portfolio_halted(true);
        telemetry.emit_snapshot_now(coords);
        return Err(format!("portfolio_daily_loss_halt:{err}"));
    }
    telemetry.set_daily_loss_snapshot(portfolio_daily_loss.snapshot());
    Ok(step.resumed)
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
    failed_venues: BTreeSet<&'static str>,
    first_err: Option<String>,
    rate_limited: bool,
}

#[derive(Debug)]
pub(super) struct ReconcileSweepStep {
    pub(super) resumed: bool,
    pub(super) completed: bool,
    pub(super) urgent_imbalance: bool,
    pub(super) first_err: Option<String>,
    pub(super) rate_limited: bool,
    pub(super) halted: bool,
}

impl ReconcileSweepState {
    pub(super) fn is_active(&self) -> bool {
        self.next_slot_idx.is_some()
    }

    #[cfg(test)]
    pub(super) fn next_slot_idx(&self) -> Option<usize> {
        self.next_slot_idx
    }

    /// Start a new sweep (if idle) or resume from `next_slot_idx`, yielding immediately when any
    /// slot confirms an unplanned residual or halts, or when `should_stop()` fires.
    pub(super) async fn advance<P, H, F, S>(
        &mut self,
        coords: &mut [PairBasisCoordinator<P, H>],
        telemetry: &mut PortfolioTelemetry,
        mut sample_now: F,
        mut should_stop: S,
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
            self.failed_venues.clear();
            self.first_err = None;
            self.rate_limited = false;
            0
        };
        let mut urgent_imbalance = false;
        let mut halted = false;

        while idx < coords.len() {
            if should_stop() {
                break;
            }
            let (pv, hv) = (
                coords[idx].config().primary.venue.as_str(),
                coords[idx].config().hedge.venue.as_str(),
            );
            if self.failed_venues.contains(pv) || self.failed_venues.contains(hv) {
                idx += 1;
                continue;
            }
            let res = coords[idx]
                .reconcile_from_venues_sampled(&mut sample_now)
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
                    self.rate_limited |= looks_like_rate_limit(&lower);
                    let _ = telemetry.record_pair_error(pv, hv, &detail, slot_now);
                    let p_hit = lower.contains(pv) || lower.contains("primary");
                    let h_hit = lower.contains(hv) || lower.contains("hedge");
                    match (p_hit, h_hit) {
                        (true, false) => {
                            self.failed_venues.insert(pv);
                        }
                        (false, true) => {
                            self.failed_venues.insert(hv);
                        }
                        _ => {
                            self.failed_venues.insert(pv);
                            self.failed_venues.insert(hv);
                        }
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

        let completed = !halted && idx >= coords.len();
        if completed {
            self.next_slot_idx = None;
            self.failed_venues.clear();
            ReconcileSweepStep {
                resumed,
                completed: true,
                urgent_imbalance,
                first_err: self.first_err.take(),
                rate_limited: std::mem::take(&mut self.rate_limited),
                halted: false,
            }
        } else {
            self.next_slot_idx = Some(idx);
            ReconcileSweepStep {
                resumed,
                completed: false,
                urgent_imbalance,
                first_err: self.first_err.clone(),
                rate_limited: self.rate_limited,
                halted,
            }
        }
    }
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
