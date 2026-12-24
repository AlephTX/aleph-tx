//! Stop sweeps share one verification fence per round and one proof budget.
use super::super::PortfolioLiveSlotReport;
use super::*;
use crate::runtime::venue_port::VenueAccountState;
use futures::future::{BoxFuture, join_all};

type LegResults<T> = (anyhow::Result<T>, anyhow::Result<T>);

/// Cap the initial pre-flatten sweep so one hung venue cannot exhaust the 30s
/// write window and starve unrelated healthy venues of flatten time.
const INITIAL_SWEEP_CAP: Duration = Duration::from_secs(10);

/// One serial lane per venue. Never let a stalled request occupy the lanes
/// of unrelated venues, and never fan out all slots against the same endpoint.
async fn venue_round<P: VenuePort, H: VenuePort, T>(
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: &impl Fn() -> u64,
    fence: Instant,
    until: Instant,
    request: impl for<'a> Fn(&'a dyn VenuePort, bool, u64, Instant) -> BoxFuture<'a, anyhow::Result<T>>,
) -> Vec<LegResults<T>> {
    let mut lanes = BTreeMap::new();
    for (slot, c) in coords.iter().enumerate() {
        let ports: [&dyn VenuePort; 2] = [c.primary_port(), c.hedge_port()];
        for (leg, port) in ports.into_iter().enumerate() {
            lanes
                .entry(port.spec().venue.as_str())
                .or_insert_with(Vec::new)
                .push((slot, leg, port, c.config().dry_run));
        }
    }
    let request = &request;
    let replies = join_all(lanes.into_values().map(|lane| async move {
        let mut results = Vec::with_capacity(lane.len());
        for (slot, leg, port, dry) in lane {
            if crate::strategy::pair_basis::ShutdownBudget::mono_now() >= until {
                break;
            }
            let task = request(port, dry, now_ms(), fence);
            let Ok(reply) = tokio::time::timeout_at(until.into(), task).await else {
                break;
            };
            results.push((slot, leg, reply));
        }
        results
    }))
    .await;
    // A timed out leg and every skipped request remain unverified.
    let mut slots: Vec<_> = (0..coords.len()).map(|_| [None, None]).collect();
    for (slot, leg, reply) in replies.into_iter().flatten() {
        slots[slot][leg] = Some(reply);
    }
    let finish = |reply: Option<anyhow::Result<T>>| {
        reply.unwrap_or_else(|| Err(anyhow::anyhow!("shutdown round deadline")))
    };
    slots
        .into_iter()
        .map(|[p, h]| (finish(p), finish(h)))
        .collect()
}

async fn stop_sweep<P: VenuePort, H: VenuePort>(
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: &impl Fn() -> u64,
    previous: Option<Instant>,
    until: Instant,
) -> (
    Vec<LegResults<usize>>,
    Vec<LegResults<VenueAccountState>>,
    Instant,
) {
    let cancel_fence = fresh_monotonic_fence(previous);
    // Reserve the second half for post-cancel reads. Both phases still
    // respect the original absolute deadline and share one fence each.
    let cancel_until = until
        - until.saturating_duration_since(crate::strategy::pair_basis::ShutdownBudget::mono_now())
            / 2;
    let cancels = venue_round(
        coords,
        now_ms,
        cancel_fence,
        cancel_until,
        |port, dry, ms, fence| {
            if dry {
                Box::pin(std::future::ready(Ok(0)))
            } else {
                port.cancel_all_since(ms, fence)
            }
        },
    )
    .await;
    let acct_fence = fresh_monotonic_fence(Some(cancel_fence));
    let accounts = venue_round(coords, now_ms, acct_fence, until, |port, _, ms, fence| {
        port.fetch_account_since(ms, fence)
    })
    .await;
    (cancels, accounts, acct_fence)
}

/// Synthetic stop without pre-existing cooldowns.
#[cfg(test)]
pub(in super::super) async fn shutdown_and_verify_portfolio<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    prev_verify_fence: Option<Instant>,
    now_ms: impl Fn() -> u64,
) -> (Vec<PortfolioLiveSlotReport>, Vec<String>) {
    shutdown_and_verify_portfolio_since(
        coords,
        prev_verify_fence,
        now_ms,
        crate::strategy::pair_basis::ShutdownBudget::mono_now(),
        None,
    )
    .await
}

pub(in super::super) async fn shutdown_and_verify_portfolio_since<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    prev_verify_fence: Option<Instant>,
    now_ms: impl Fn() -> u64,
    start: Instant,
    telemetry: Option<&PortfolioTelemetry>,
) -> (Vec<PortfolioLiveSlotReport>, Vec<String>) {
    let mut budget = crate::strategy::pair_basis::ShutdownBudget::new(start);
    let now_mono = crate::strategy::pair_basis::ShutdownBudget::mono_now();
    let remaining = budget.write_until.saturating_duration_since(now_mono);
    let initial_sweep_until = if remaining > Duration::from_secs(6) {
        now_mono + INITIAL_SWEEP_CAP.min(remaining / 2)
    } else {
        budget.write_until
    };
    let (cancels, accts, acct_fence) =
        stop_sweep(coords, &now_ms, prev_verify_fence, initial_sweep_until).await;
    budget.last_fence = Some(acct_fence);
    let now = now_ms();
    for ((c, cancel), account) in coords.iter().zip(&cancels).zip(&accts) {
        for (v, cancel, acct) in [
            (c.config().primary.venue, &cancel.0, &account.0),
            (c.config().hedge.venue, &cancel.1, &account.1),
        ] {
            if telemetry.is_some_and(|t| t.venue_in_cooldown(v.as_str(), now))
                || [cancel.as_ref().err(), acct.as_ref().err()]
                    .into_iter()
                    .flatten()
                    .any(|e| {
                        looks_like_rate_limit(&crate::runtime::venue_port::verification_error(e))
                    })
            {
                budget.rate_limited(v);
            }
        }
    }
    let mut any_flatten_dispatched = false;
    for (idx, c) in coords.iter_mut().enumerate() {
        let (dispatched, res) = c
            .flatten_prepared_in(now_ms(), &cancels[idx], &accts[idx], &mut budget)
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
    let needs_retry_verify = coords
        .iter()
        .zip(&cancels)
        .zip(&accts)
        .any(|((c, cancel), acct)| {
            [
                (c.config().primary.venue, &cancel.0, &acct.0),
                (c.config().hedge.venue, &cancel.1, &acct.1),
            ]
            .into_iter()
            .any(|(v, c_res, a_res)| {
                (c_res.is_err() || a_res.is_err()) && !budget.is_rate_limited(v)
            })
        });
    let (verify_cancels, verify_accts) = if any_flatten_dispatched
        || needs_retry_verify
        || crate::strategy::pair_basis::ShutdownBudget::mono_now() >= budget.write_until
    {
        let (fc, fa, _) = stop_sweep(coords, &now_ms, budget.last_fence, budget.verify_until).await;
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
