//! Stop sweeps share one verification fence per round and one proof budget.
use super::super::PortfolioLiveSlotReport;
use super::*;
async fn bounded_round<T>(
    until: Instant,
    task: impl Future<Output = (anyhow::Result<T>, anyhow::Result<T>)>,
) -> (anyhow::Result<T>, anyhow::Result<T>) {
    if Instant::now() < until
        && let Ok(done) = tokio::time::timeout_at(until.into(), task).await
    {
        return done;
    }
    (
        Err(anyhow::anyhow!("shutdown round deadline")),
        Err(anyhow::anyhow!("shutdown round deadline")),
    )
}

/// Synthetic stop without pre-existing cooldowns.
#[cfg(test)]
pub(in super::super) async fn shutdown_and_verify_portfolio<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    prev_verify_fence: Option<Instant>,
    now_ms: impl Fn() -> u64,
) -> (Vec<PortfolioLiveSlotReport>, Vec<String>) {
    shutdown_and_verify_portfolio_since(coords, prev_verify_fence, now_ms, Instant::now(), None)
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
    let cancel_fence = fresh_monotonic_fence(prev_verify_fence);
    let mut cancels = Vec::with_capacity(coords.len());
    for c in coords.iter() {
        cancels.push(
            bounded_round(
                budget.write_until,
                c.cancel_orders_for_shutdown(now_ms(), Some(cancel_fence)),
            )
            .await,
        );
    }
    let acct_fence = fresh_monotonic_fence(Some(cancel_fence));
    budget.last_fence = Some(acct_fence);
    let mut accts = Vec::with_capacity(coords.len());
    for c in coords.iter() {
        accts.push(
            bounded_round(
                budget.write_until,
                c.fetch_accounts_for_shutdown(now_ms(), Some(acct_fence)),
            )
            .await,
        );
    }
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
    let (verify_cancels, verify_accts) =
        if any_flatten_dispatched || Instant::now() >= budget.write_until {
            let final_cancel_fence =
                fresh_monotonic_fence(Some(budget.last_fence.unwrap_or(acct_fence)));
            let mut fc = Vec::with_capacity(coords.len());
            for c in coords.iter() {
                fc.push(
                    bounded_round(
                        budget.verify_until,
                        c.cancel_orders_for_shutdown(now_ms(), Some(final_cancel_fence)),
                    )
                    .await,
                );
            }
            let final_verify_fence = fresh_monotonic_fence(Some(final_cancel_fence));
            let mut fa = Vec::with_capacity(coords.len());
            for c in coords.iter() {
                fa.push(
                    bounded_round(
                        budget.verify_until,
                        c.fetch_accounts_for_shutdown(now_ms(), Some(final_verify_fence)),
                    )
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
