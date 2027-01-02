//! Stop sweeps share one verification fence per round and one proof budget.
use super::super::PortfolioLiveSlotReport;
use super::*;
use crate::runtime::venue_port::{ShutdownObservationWindow, VenueAccountState, VenueKind};

#[path = "pair_basis_portfolio_fenced_observation.rs"]
mod fenced_observation;
use crate::strategy::pair_basis::{ShutdownBudget, SweepFences};
use futures::future::{BoxFuture, join_all};
use rust_decimal::prelude::ToPrimitive;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

type LegResults<T> = (anyhow::Result<T>, anyhow::Result<T>);
type OptionalLegResults<T> = (Option<anyhow::Result<T>>, Option<anyhow::Result<T>>);

/// Cap the initial pre-flatten sweep so one hung venue cannot exhaust the 30s
/// write window and starve unrelated healthy venues of flatten time.
const INITIAL_SWEEP_CAP: Duration = Duration::from_secs(10);

/// A transient rollback anywhere in a sweep breaks the ordering of the
/// evidence, even if the clock catches up before the final account check.
/// Preserve the actual samples and retain the fault through every retry.
#[derive(Default)]
struct SweepClock {
    high: AtomicU64,
    regressed: AtomicBool,
}

impl SweepClock {
    fn sample(&self, at: u64) -> u64 {
        if at < self.high.fetch_max(at, Ordering::Relaxed) {
            self.regressed.store(true, Ordering::Relaxed);
        }
        at
    }

    fn regressed(&self) -> bool {
        self.regressed.load(Ordering::Relaxed)
    }
}

/// One serial lane per venue. Never let a stalled request occupy the lanes
/// of unrelated venues, and never fan out all slots against the same endpoint.
/// Legs where `include_leg(slot, is_primary)` is `false` are skipped without
/// touching the venue and return `None`.
async fn venue_round<P: VenuePort, H: VenuePort, T>(
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: &impl Fn() -> u64,
    fence: Instant,
    until: Instant,
    fences: &SweepFences,
    include_leg: impl Fn(usize, bool) -> bool,
    request: impl for<'a> Fn(&'a dyn VenuePort, bool, u64, Instant) -> BoxFuture<'a, anyhow::Result<T>>,
) -> Vec<OptionalLegResults<T>> {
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
            let guarded = fences.run(port.spec().venue, task);
            let Ok(reply) = tokio::time::timeout_at(until.into(), guarded).await else {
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
    budget: &ShutdownBudget,
    observe_final_round: bool,
    include_leg: impl Fn(usize, bool) -> bool,
) -> (
    Vec<OptionalLegResults<usize>>,
    Vec<OptionalLegResults<VenueAccountState>>,
    ShutdownObservationWindow,
) {
    let fences = SweepFences::default();
    let phase4_ns = if observe_final_round {
        crate::order_budget::rest_load::e4_boundary(4)
    } else {
        None
    };
    let list_start_ms = now_ms();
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
        &fences,
        &include_leg,
        |port, dry, ms, fence| {
            if dry {
                Box::pin(std::future::ready(Ok(0)))
            } else if budget.is_rate_limited(port.spec().venue) {
                Box::pin(async move {
                    let count = port.shutdown_open_orders_absent_since(ms, fence).await?;
                    anyhow::ensure!(count == 0, "missing shutdown order absence proof");
                    Ok(0)
                })
            } else {
                port.cancel_all_since(ms, fence)
            }
        },
    )
    .await;
    let acct_fence = fresh_monotonic_fence(Some(cancel_fence));
    if observe_final_round {
        crate::order_budget::rest_load::e4_boundary_after(5, phase4_ns);
    }
    // Verification caches coalesce a whole venue round. A slot may
    // legitimately get an earlier request's timestamp from that round,
    // never a pre-cancel snapshot or a time beyond its own request.
    let round_ms = now_ms();
    let accounts = venue_round(
        coords,
        now_ms,
        acct_fence,
        until,
        &fences,
        &include_leg,
        |port, _, ms, fence| {
            Box::pin(async move {
                let st = port.fetch_account_since(ms, fence).await?;
                anyhow::ensure!(
                    st.observed_at_ms != 0 && (round_ms..=ms).contains(&st.observed_at_ms),
                    "shutdown account outside post-cancel round"
                );
                Ok(st)
            })
        },
    )
    .await;
    let window = ShutdownObservationWindow {
        list_fence: cancel_fence,
        account_fence: acct_fence,
        list_start_ms,
        account_start_ms: round_ms,
        end_ms: now_ms(),
    };
    (cancels, accounts, window)
}

fn unwrap_leg_pair<T>(pair: OptionalLegResults<T>) -> LegResults<T> {
    (
        pair.0
            .unwrap_or_else(|| Err(anyhow::anyhow!("shutdown leg omitted from sweep"))),
        pair.1
            .unwrap_or_else(|| Err(anyhow::anyhow!("shutdown leg omitted from sweep"))),
    )
}

async fn stop_sweep<P: VenuePort, H: VenuePort>(
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: &impl Fn() -> u64,
    previous: Option<Instant>,
    until: Instant,
    budget: &ShutdownBudget,
) -> (
    Vec<LegResults<usize>>,
    Vec<LegResults<VenueAccountState>>,
    Instant,
    u64,
) {
    let (cancels, accounts, window) = stop_sweep_selected(
        coords,
        now_ms,
        previous,
        until,
        budget,
        false,
        |idx, primary| {
            let cfg = coords[idx].config();
            !budget.is_rate_limited(if primary {
                cfg.primary.venue
            } else {
                cfg.hedge.venue
            })
        },
    )
    .await;
    (
        cancels.into_iter().map(unwrap_leg_pair).collect(),
        accounts.into_iter().map(unwrap_leg_pair).collect(),
        window.account_fence,
        window.account_start_ms,
    )
}

// A retry must replace the whole pair. If a later slot has fenced one
// venue, its skipped leg cannot inherit a successful pre-retry snapshot.
fn verified_pair<T>((original, retry): (LegResults<T>, OptionalLegResults<T>)) -> LegResults<T> {
    match retry {
        (None, None) => original,
        pair => unwrap_leg_pair(pair),
    }
}

/// A single-pair runner must carry the original submission fences through
/// verification too. A fresh timestamp alone would allow a second write
/// via cancel_all_since in the very family that just throttled an order.
pub(in crate::runtime) async fn verify_single_after_shutdown<P: VenuePort, H: VenuePort>(
    coord: &mut PairBasisCoordinator<P, H>,
    now_ms: impl Fn() -> u64,
    budget: &mut ShutdownBudget,
) -> anyhow::Result<()> {
    let clock = SweepClock::default();
    let now_ms = || clock.sample(now_ms());
    let (cancels, accounts, window) = stop_sweep_selected(
        std::slice::from_ref(coord),
        &now_ms,
        budget.last_fence,
        budget.verify_until,
        budget,
        false,
        |_, primary| {
            let venue = if primary {
                coord.config().primary.venue
            } else {
                coord.config().hedge.venue
            };
            !budget.is_rate_limited(venue)
                || (coord.shutdown_dispatched() && budget.can_read_fenced_sweep(venue))
        },
    )
    .await;
    let Some((cancel, account)) = cancels.into_iter().zip(accounts).next() else {
        anyhow::bail!("missing shutdown verification round")
    };
    let cancels = unwrap_leg_pair(cancel);
    let accounts = unwrap_leg_pair(account);
    let start = window.account_start_ms;
    let checked_at = now_ms();
    let flat = coord
        .shutdown_round_failures(start, checked_at, &cancels, &accounts)
        .is_empty();
    let (at, failure) = finish_protection(
        std::slice::from_ref(coord),
        budget,
        flat,
        checked_at,
        &clock,
        &now_ms,
    )
    .await;
    coord.finalize_shutdown_with_cleanup(start, at, cancels, accounts, failure)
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

#[cfg(test)]
pub(in super::super) async fn shutdown_and_verify_portfolio_since<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    prev_verify_fence: Option<Instant>,
    now_ms: impl Fn() -> u64,
    start: Instant,
    telemetry: Option<&PortfolioTelemetry>,
) -> (Vec<PortfolioLiveSlotReport>, Vec<String>) {
    shutdown_and_verify_portfolio_observed(
        coords,
        prev_verify_fence,
        now_ms,
        start,
        telemetry,
        false,
        coords.len(),
    )
    .await
}

pub(in super::super) async fn shutdown_and_verify_portfolio_observed<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    prev_verify_fence: Option<Instant>,
    now_ms: impl Fn() -> u64,
    start: Instant,
    telemetry: Option<&PortfolioTelemetry>,
    observe_e4_stop: bool,
    expected_slots: usize,
) -> (Vec<PortfolioLiveSlotReport>, Vec<String>) {
    let mut budget =
        crate::strategy::pair_basis::ShutdownBudget::for_portfolio(start, coords.len());
    let now_mono = crate::strategy::pair_basis::ShutdownBudget::mono_now();
    let remaining = budget.write_until.saturating_duration_since(now_mono);
    let initial_sweep_until = if remaining > Duration::from_secs(6) {
        now_mono + INITIAL_SWEEP_CAP.min(remaining / 2)
    } else {
        budget.write_until
    };
    // Latch true 429/outage fences *before* even the passive cancel pass (ignoring local non-outage
    // single-slot error backoff so a local lineage/validation halt never fences unrelated slots).
    if let Some(telemetry) = telemetry {
        let now = now_ms();
        for c in coords.iter() {
            for venue in [c.config().primary.venue, c.config().hedge.venue] {
                if telemetry.venue_shutdown_fenced(venue, now) {
                    budget.rate_limited(venue);
                }
            }
        }
    }
    // A later slot can have seen the last pre-stop throttle. Inherit
    // every slot's fence before touching the first resting order.
    for c in coords.iter() {
        c.inherit_passive_limits(&mut budget);
    }
    for c in coords.iter_mut() {
        if c.has_active_passive_exit()
            && let Err(err) = c
                .drain_active_passive_exit_for_shutdown_in(
                    &now_ms,
                    initial_sweep_until,
                    &mut budget,
                )
                .await
        {
            tracing::warn!(
                pair_id = %c.config().pair_id,
                error = %err,
                "pair_basis passive exit pre-shutdown drain failed; proceeding fail-closed"
            );
        }
    }
    let clock = SweepClock::default();
    let now_ms = || clock.sample(now_ms());
    let (cancels, accts, acct_fence, round_ms) = stop_sweep(
        coords,
        &now_ms,
        prev_verify_fence,
        initial_sweep_until,
        &budget,
    )
    .await;
    budget.last_fence = Some(acct_fence);
    for ((c, cancel), account) in coords.iter().zip(&cancels).zip(&accts) {
        for (v, cancel, acct) in [
            (c.config().primary.venue, &cancel.0, &account.0),
            (c.config().hedge.venue, &cancel.1, &account.1),
        ] {
            budget.observe_initial_leg(v, cancel, acct);
        }
    }
    let mut any_flatten_dispatched = false;
    let mut slot_dispatched = vec![false; coords.len()];
    // Risk-prioritized stable flatten order: unhedged single-leg residuals first
    // (descending residual magnitude), paired open positions next (descending open
    // notional), and already-flat slots last (ties preserve original slot order).
    let mut flatten_order: Vec<usize> = (0..coords.len()).collect();
    flatten_order.sort_by(|&a, &b| {
        let key = |idx: usize| -> (u8, i64) {
            let p = accts[idx]
                .0
                .as_ref()
                .map_or(rust_decimal::Decimal::ZERO, |s| s.position_qty);
            let h = accts[idx]
                .1
                .as_ref()
                .map_or(rust_decimal::Decimal::ZERO, |s| s.position_qty);
            let residual = (p + h).abs();
            let gross = p.abs().max(h.abs());
            let open_ntl = coords[idx].open_notional_usd().max(0.0);
            if !residual.is_zero() {
                let score = (residual.to_f64().unwrap_or(0.0) * 1_000_000.0 + open_ntl) as i64;
                (0, -score)
            } else if !gross.is_zero() {
                let score = (open_ntl * 1_000.0 + gross.to_f64().unwrap_or(0.0) * 1_000.0) as i64;
                (1, -score)
            } else {
                (2, 0)
            }
        };
        key(a).cmp(&key(b))
    });
    for idx in flatten_order {
        let at = now_ms();
        if clock.regressed() {
            break;
        }
        let c = &mut coords[idx];
        budget.set_e4_slot(idx);
        let (dispatched, res) = c
            .flatten_prepared_round(
                Some(acct_fence),
                round_ms,
                at,
                &cancels[idx],
                &accts[idx],
                &mut budget,
            )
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
    //   A fenced family may use the reserved read-only listing and account round only.
    // - Without writes, retry both legs of an affected slot together.
    //   Do not combine an old flat sibling with a later post-cancel read.
    //   Never retry fenced domains just because their peer timed out.
    let retry_mask: Vec<[bool; 2]> = coords
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let p_venue = c.config().primary.venue;
            let h_venue = c.config().hedge.venue;
            let p_failed = cancels[idx].0.is_err() || accts[idx].0.is_err();
            let h_failed = cancels[idx].1.is_err() || accts[idx].1.is_err();
            let select = |venue| {
                if budget.is_rate_limited(venue) {
                    slot_dispatched[idx] && budget.can_read_fenced_sweep(venue)
                } else {
                    any_flatten_dispatched || p_failed || h_failed || write_window_expired
                }
            };
            [select(p_venue), select(h_venue)]
        })
        .collect();
    let any_selected = retry_mask.iter().any(|[p, h]| *p || *h);
    let must_refresh = any_flatten_dispatched || write_window_expired;
    let mut final_ms = round_ms;
    let (verify_cancels, verify_accts) = if any_selected || must_refresh {
        let (mut fc, fa, window) = stop_sweep_selected(
            coords,
            &now_ms,
            budget.last_fence,
            budget.verify_until,
            &budget,
            observe_e4_stop,
            |slot, is_primary| retry_mask[slot][usize::from(!is_primary)],
        )
        .await;
        if must_refresh {
            final_ms = window.account_start_ms;
            if any_flatten_dispatched && budget.is_rate_limited(VenueKind::Arcus) {
                for (i, coord) in coords.iter().enumerate() {
                    // Keep the primary omitted and unverified. Even a complete
                    // observation can only explain an existing failure.
                    if coord.config().primary.venue == VenueKind::Arcus
                        && !slot_dispatched[i]
                        && fc[i].0.is_none()
                        && fa[i].0.is_none()
                    {
                        let reason = fenced_observation::classify(
                            coord,
                            &cancels[i],
                            &accts[i],
                            round_ms,
                            (&fc[i].1, &fa[i].1),
                            window,
                            budget.verify_until,
                        );
                        fc[i].0 = Some(Err(anyhow::anyhow!(
                            "shutdown leg omitted from sweep ({reason})"
                        )));
                    }
                }
            }
            // No pre-write or expired evidence, even for an initially flat
            // sibling market skipped because it shares a locked domain.
            (
                fc.into_iter().map(unwrap_leg_pair).collect(),
                fa.into_iter().map(unwrap_leg_pair).collect(),
            )
        } else {
            (
                cancels.into_iter().zip(fc).map(verified_pair).collect(),
                accts.into_iter().zip(fa).map(verified_pair).collect(),
            )
        }
    } else {
        (cancels, accts)
    };
    // Do not persist CleanShutdown until all required account-level writes
    // are known to have succeeded. No journal can retroactively undo a clean
    // tail if the task dies while disarming a lease.
    let mut unverified_errs = Vec::new();
    let checked_at = now_ms();
    let (at, cleanup_failure) = if coords.len() != expected_slots
        || verify_cancels.len() != expected_slots
        || verify_accts.len() != expected_slots
    {
        unverified_errs.push("shutdown roster mismatch".to_owned());
        (checked_at, Some("shutdown_roster_mismatch"))
    } else {
        let flat = coords.iter().zip(&verify_cancels).zip(&verify_accts).all(
            |((c, cancels), accounts)| {
                c.shutdown_round_failures(final_ms, checked_at, cancels, accounts)
                    .is_empty()
            },
        );
        finish_protection(coords, &mut budget, flat, checked_at, &clock, &now_ms).await
    };
    let mut slot_reports = Vec::with_capacity(coords.len());
    for ((c, slot_cancels), slot_accts) in coords.iter_mut().zip(verify_cancels).zip(verify_accts) {
        let res = c.finalize_shutdown_with_cleanup(
            final_ms,
            at,
            slot_cancels,
            slot_accts,
            cleanup_failure,
        );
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

async fn finish_protection<P: VenuePort, H: VenuePort>(
    coords: &[PairBasisCoordinator<P, H>],
    budget: &mut ShutdownBudget,
    flat: bool,
    checked_at: u64,
    clock: &SweepClock,
    now_ms: &impl Fn() -> u64,
) -> (u64, Option<&'static str>) {
    // A later wall-clock sample must not turn a failed check into a clean
    // shutdown after that failure caused the disarm to be skipped.
    if clock.regressed() {
        return (checked_at, Some("shutdown_clock_regression"));
    }
    if !flat {
        return (checked_at, None);
    }
    let released = disarm_passive_dms(coords, budget).await;
    let at = now_ms();
    let failure = if !released {
        Some("passive_dms_disarm_unverified")
    } else if at < checked_at {
        Some("shutdown_clock_regression")
    } else {
        None
    };
    (at, failure)
}

// The DMS is account-wide. A failed disarm keeps the registry entry, so
// another market on the same account would otherwise send the same write.
pub(in super::super) async fn disarm_passive_dms<P: VenuePort, H: VenuePort>(
    coords: &[PairBasisCoordinator<P, H>],
    budget: &mut ShutdownBudget,
) -> bool {
    let mut verified = true;
    for c in coords {
        for port in [
            c.primary_port() as &dyn VenuePort,
            c.hedge_port() as &dyn VenuePort,
        ] {
            if !port.passive_dms_may_be_armed() {
                continue;
            }
            let venue = port.spec().venue;
            if budget.is_rate_limited(venue) {
                verified = false;
                continue;
            }
            let deadline = budget.write_until;
            if ShutdownBudget::mono_now() >= deadline {
                return false;
            }
            let reply = tokio::time::timeout_at(
                deadline.into(),
                port.disarm_passive_dms_after_clean_shutdown(true),
            )
            .await;
            if !matches!(reply, Ok(Ok(()))) || ShutdownBudget::mono_now() >= deadline {
                verified = false;
                budget.rate_limited(venue);
                tracing::warn!(
                    venue = venue.as_str(),
                    "passive DMS disarm unverified, further writes fenced"
                );
            }
        }
    }
    verified
}

#[cfg(test)]
#[path = "pair_basis_portfolio_m50_tests.rs"]
mod m50_tests;
