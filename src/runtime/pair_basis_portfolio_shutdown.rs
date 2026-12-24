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
/// Legs where `include_leg(slot, is_primary)` is `false` are skipped without
/// touching the venue and return `None`.
async fn venue_round<P: VenuePort, H: VenuePort, T>(
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: &impl Fn() -> u64,
    fence: Instant,
    until: Instant,
    include_leg: impl Fn(usize, bool) -> bool,
    request: impl for<'a> Fn(&'a dyn VenuePort, bool, u64, Instant) -> BoxFuture<'a, anyhow::Result<T>>,
) -> Vec<(Option<anyhow::Result<T>>, Option<anyhow::Result<T>>)> {
    let mut lanes = BTreeMap::new();
    let mut selected: Vec<[bool; 2]> = vec![[false, false]; coords.len()];
    for (slot, c) in coords.iter().enumerate() {
        let ports: [&dyn VenuePort; 2] = [c.primary_port(), c.hedge_port()];
        for (leg, port) in ports.into_iter().enumerate() {
            if !include_leg(slot, leg == 0) {
                continue;
            }
            selected[slot][leg] = true;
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
    // A timed out selected leg and every skipped selected request remain unverified.
    let mut slots: Vec<_> = (0..coords.len()).map(|_| [None, None]).collect();
    for (slot, leg, reply) in replies.into_iter().flatten() {
        slots[slot][leg] = Some(reply);
    }
    let finish = |was_selected: bool, reply: Option<anyhow::Result<T>>| {
        if !was_selected {
            None
        } else {
            Some(reply.unwrap_or_else(|| Err(anyhow::anyhow!("shutdown round deadline"))))
        }
    };
    slots
        .into_iter()
        .zip(selected)
        .map(|([p, h], [sp, sh])| (finish(sp, p), finish(sh, h)))
        .collect()
}

async fn stop_sweep_selected<P: VenuePort, H: VenuePort>(
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: &impl Fn() -> u64,
    previous: Option<Instant>,
    until: Instant,
    include_leg: impl Fn(usize, bool) -> bool,
) -> (
    Vec<(Option<anyhow::Result<usize>>, Option<anyhow::Result<usize>>)>,
    Vec<(
        Option<anyhow::Result<VenueAccountState>>,
        Option<anyhow::Result<VenueAccountState>>,
    )>,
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
        &include_leg,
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
    let accounts = venue_round(
        coords,
        now_ms,
        acct_fence,
        until,
        &include_leg,
        |port, _, ms, fence| port.fetch_account_since(ms, fence),
    )
    .await;
    (cancels, accounts, acct_fence)
}

fn unwrap_leg_pair<T>(
    pair: (Option<anyhow::Result<T>>, Option<anyhow::Result<T>>),
) -> LegResults<T> {
    (
        pair.0
            .unwrap_or_else(|| Err(anyhow::anyhow!("shutdown round deadline"))),
        pair.1
            .unwrap_or_else(|| Err(anyhow::anyhow!("shutdown round deadline"))),
    )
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
    let (cancels, accounts, acct_fence) =
        stop_sweep_selected(coords, now_ms, previous, until, |_, _| true).await;
    (
        cancels.into_iter().map(unwrap_leg_pair).collect(),
        accounts.into_iter().map(unwrap_leg_pair).collect(),
        acct_fence,
    )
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
    let mut slot_dispatched = vec![false; coords.len()];
    for (idx, c) in coords.iter_mut().enumerate() {
        let (dispatched, res) = c
            .flatten_prepared_in(now_ms(), &cancels[idx], &accts[idx], &mut budget)
            .await;
        slot_dispatched[idx] = dispatched;
        any_flatten_dispatched |= dispatched;
        if let Err(err) = res {
            tracing::warn!(
                pair_id = %c.config().pair_id,
                error = %err,
                "pair_basis_portfolio shutdown flatten error; proceeding to fail-closed verification"
            );
        }
    }
    let write_window_expired =
        crate::strategy::pair_basis::ShutdownBudget::mono_now() >= budget.write_until;
    // Per-leg selective verification mask:
    // - Slots with real flatten writes ALWAYS require post-write verification on both legs.
    // - Without writes, only failed legs on non-rate-limited venues (respecting shared HL
    //   family cooldown in `budget.is_rate_limited`) are retried so an unrelated timeout on
    //   one venue never hammers a rate-limited venue or needlessly re-scans already clean legs.
    let retry_mask: Vec<[bool; 2]> = coords
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let p_venue = c.config().primary.venue;
            let h_venue = c.config().hedge.venue;
            let p_failed = cancels[idx].0.is_err() || accts[idx].0.is_err();
            let h_failed = cancels[idx].1.is_err() || accts[idx].1.is_err();
            let p_retry = if any_flatten_dispatched {
                slot_dispatched[idx] || !budget.is_rate_limited(p_venue)
            } else {
                !budget.is_rate_limited(p_venue) && (p_failed || write_window_expired)
            };
            let h_retry = if any_flatten_dispatched {
                slot_dispatched[idx] || !budget.is_rate_limited(h_venue)
            } else {
                !budget.is_rate_limited(h_venue) && (h_failed || write_window_expired)
            };
            [p_retry, h_retry]
        })
        .collect();
    let any_selected = retry_mask.iter().any(|[p, h]| *p || *h);
    let (verify_cancels, verify_accts) = if any_selected {
        let (fc, fa, _) = stop_sweep_selected(
            coords,
            &now_ms,
            budget.last_fence,
            budget.verify_until,
            |slot, is_primary| retry_mask[slot][usize::from(!is_primary)],
        )
        .await;
        let merged_cancels = cancels
            .into_iter()
            .zip(fc)
            .map(|((p0, h0), (p1, h1))| (p1.unwrap_or(p0), h1.unwrap_or(h0)))
            .collect();
        let merged_accts = accts
            .into_iter()
            .zip(fa)
            .map(|((p0, h0), (p1, h1))| (p1.unwrap_or(p0), h1.unwrap_or(h0)))
            .collect();
        (merged_cancels, merged_accts)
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
