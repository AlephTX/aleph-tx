use super::live_reconcile::LiveStaticCtx;
use super::venues::{ShmBookFeed, Valuation, fetch_arcus_book, fetch_hl_book};
use crate::runtime::runners::entropy_lighter::venues::is_fresh_leg_book;
use crate::strategy::arcus_xyz_basis::{
    SequentialLeg2Decision, plan_sequential_leg2_at_touch, to_normalized_pair,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::oneleg::{BasisVenue, LegOrderPlan};
use aleph_domain::Clock;
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use std::time::Duration;

/// Returned only before handing a follow-up to the transport.
#[derive(Debug, thiserror::Error)]
#[error("sequential follow-up expired before transport; keep restart barrier armed")]
pub(super) struct UnsentFollowupExpired;

pub(super) struct SequentialRecovery {
    started_ns: u64,
    last_first: Option<NormalizedLegBook>,
    pub(super) allow_hedge: bool,
    pub(super) submit_before_ns: u64,
}

impl SequentialRecovery {
    pub(super) fn new(started_ns: u64) -> Self {
        Self {
            started_ns,
            last_first: None,
            allow_hedge: true,
            submit_before_ns: 0,
        }
    }
}

fn quote_deadline_ns(
    book: &NormalizedLegBook,
    max_age_ms: u64,
    skew_ms: u64,
    wall_ns: u64,
    mono_ns: u64,
) -> u64 {
    // The freshness policy uses inclusive millisecond ages. Convert the first invalid
    // millisecond to one monotonic instant before waiting for a signer.
    let first_invalid_ms = book
        .receipt_ms
        .min(book.source_ms.saturating_add(skew_ms))
        .saturating_add(max_age_ms)
        .saturating_add(1);
    mono_ns.saturating_add(
        first_invalid_ms
            .saturating_mul(1_000_000)
            .saturating_sub(wall_ns),
    )
}

async fn fetch_protection_book(
    ctx: &LiveStaticCtx<'_>,
    venue: BasisVenue,
) -> Result<NormalizedLegBook> {
    match venue {
        BasisVenue::Arcus => {
            let book = fetch_arcus_book(ctx.handles, ctx.cfg, ctx.clock).await?;
            NormalizedLegBook::from_l1(
                book.source_ms,
                book.receipt_ms,
                book.bid_px,
                book.bid_sz,
                book.ask_px,
                book.ask_sz,
            )
        }
        BasisVenue::Hyperliquid => {
            let (book, receipt) = fetch_hl_book(ctx.handles, ctx.cfg, ctx.clock).await?;
            let bbo = book.bbo;
            NormalizedLegBook::from_l1(
                bbo.timestamp_ms,
                receipt,
                bbo.bid,
                bbo.bid_size,
                bbo.ask,
                bbo.ask_size,
            )
        }
    }
}

/// Confirmation and the public BBO refresh spend the same one-leg recovery window.
///
/// For `reduce_only` exits (`exit_pair`), a filled Leg 1 has already closed that venue's position
/// and left `plan.hedge_leg` exposed; we MUST immediately dispatch a reduce-only close on
/// `plan.hedge_leg` rather than attempting an impossible reduce-only flatten on the now-flat Leg 1.
#[allow(clippy::too_many_arguments)]
pub(super) async fn plan_verified_followup(
    ctx: &LiveStaticCtx<'_>,
    mut shm: Option<&mut ShmBookFeed>,
    previous: &Valuation,
    plan: &LegOrderPlan,
    reduce_only: bool,
    filled: Decimal,
    price: Decimal,
    recovery: &mut SequentialRecovery,
) -> Result<SequentialLeg2Decision> {
    if filled <= Decimal::ZERO {
        return Ok(SequentialLeg2Decision::SkipHedgeZeroFirstFill);
    }
    let started_ns = recovery.started_ns;
    let elapsed = || ctx.clock.now_monotonic_ns().0.saturating_sub(started_ns);
    let window_ms = u64::try_from(ctx.cfg.oneleg_recovery.max_recovery_window_ms).unwrap_or(0);
    let deadline = started_ns.saturating_add(window_ms.saturating_mul(1_000_000));
    let remaining_ns = || deadline.saturating_sub(ctx.clock.now_monotonic_ns().0);
    let clock_pair = || {
        let mono = ctx.clock.now_monotonic_ns().0;
        let wall = ctx.clock.now_unix_ns().max(
            previous
                .sampled_ms
                .saturating_mul(1_000_000)
                .saturating_add(mono.saturating_sub(previous.sampled_mono_ns)),
        );
        (wall, mono)
    };
    let skew = ctx.cfg.max_venue_clock_skew_ms;
    if reduce_only {
        let (hedge_id, hedge_age) = match plan.hedge_leg {
            BasisVenue::Arcus => (
                ctx.cfg.shm_book_feed.arcus_exchange_id,
                ctx.cfg.max_arcus_book_age_ms,
            ),
            BasisVenue::Hyperliquid => (
                ctx.cfg.shm_book_feed.hl_exchange_id,
                ctx.cfg.max_hl_book_age_ms,
            ),
        };
        let fresh_hedge = |book: &NormalizedLegBook| {
            is_fresh_leg_book(book, clock_pair().0 / 1_000_000, hedge_age, skew)
        };
        let local_hedge = shm
            .as_deref_mut()
            .and_then(|feed| feed.inner.read_exchange(hedge_id))
            .and_then(|b| {
                NormalizedLegBook::from_l1(
                    b.source_ms,
                    b.feeder_receipt_ms?,
                    b.bid_px,
                    b.bid_sz,
                    b.ask_px,
                    b.ask_sz,
                )
                .ok()
            })
            .filter(fresh_hedge);
        let hedge = if let Some(local) = local_hedge {
            local
        } else {
            let read = fetch_protection_book(ctx, plan.hedge_leg);
            tokio::time::timeout(Duration::from_millis(hedge_age), read)
                .await
                .ok()
                .and_then(Result::ok)
                .filter(fresh_hedge)
                .context(
                    "no valid sequential recovery book for the surviving exit leg; keeping restart barrier armed",
                )?
        };
        let (wall_ns, mono_ns) = clock_pair();
        let touch = if plan.hedge_leg_is_buy {
            hedge.ask_px
        } else {
            hedge.bid_px
        };
        let slip =
            Decimal::try_from(ctx.cfg.oneleg_recovery.flatten_slippage_bps.max(0.0) / 10_000.0)
                .unwrap_or(Decimal::ZERO);
        let limit_px = if plan.hedge_leg_is_buy {
            touch * (Decimal::ONE + slip)
        } else {
            touch * (Decimal::ONE - slip)
        };
        recovery.submit_before_ns = quote_deadline_ns(&hedge, hedge_age, skew, wall_ns, mono_ns);
        return Ok(SequentialLeg2Decision::DispatchBoundedHedge {
            hedge_venue: plan.hedge_leg,
            hedge_is_buy: plan.hedge_leg_is_buy,
            qty: filled,
            hedge_limit_px: limit_px,
            projected_net_bps: 0.0,
        });
    }
    let (arc, hl) = if let Some((arc, hl, rx)) = shm
        .as_deref_mut()
        .and_then(|feed| feed.read_books(ctx.cfg, ctx.clock.now_unix_ms()))
    {
        (Some(arc), Some((hl, rx)))
    } else if recovery.allow_hedge
        && let Some(timeout) = std::num::NonZeroU64::new(remaining_ns())
    {
        let timeout = Duration::from_nanos(timeout.get());
        let (arc, hl) = tokio::join!(
            tokio::time::timeout(timeout, fetch_arcus_book(ctx.handles, ctx.cfg, ctx.clock)),
            tokio::time::timeout(timeout, fetch_hl_book(ctx.handles, ctx.cfg, ctx.clock))
        );
        (arc.ok().and_then(Result::ok), hl.ok().and_then(Result::ok))
    } else {
        (None, None)
    };
    let both_refreshed = arc.is_some() && hl.is_some();
    let (hl_book, hl_rx) = hl
        .as_ref()
        .map_or((&previous.hl, previous.hl_rx), |(h, t)| (h, *t));
    let (arc_book, hl_book) =
        to_normalized_pair(arc.as_ref().unwrap_or(&previous.arc), hl_book, hl_rx);
    let (first, first_age, hedge, hedge_age) = match plan.first_leg {
        BasisVenue::Arcus => (
            &arc_book,
            ctx.cfg.max_arcus_book_age_ms,
            &hl_book,
            ctx.cfg.max_hl_book_age_ms,
        ),
        BasisVenue::Hyperliquid => (
            &hl_book,
            ctx.cfg.max_hl_book_age_ms,
            &arc_book,
            ctx.cfg.max_arcus_book_age_ms,
        ),
    };
    let first_refreshed = match plan.first_leg {
        BasisVenue::Arcus => arc.is_some(),
        BasisVenue::Hyperliquid => hl.is_some(),
    };
    let post_confirm_first = if first_refreshed {
        Some(first)
    } else {
        recovery.last_first.as_ref()
    };
    let fresh = |book: &NormalizedLegBook| {
        is_fresh_leg_book(book, clock_pair().0 / 1_000_000, first_age, skew)
    };
    let refreshed_first;
    let first = if let Some(book) = post_confirm_first.filter(|b| fresh(b)) {
        book
    } else {
        // After a confirmed fill, protection may outlive the hedge window. Only the exposed
        // venue may be refreshed here, once, and it can only authorize a reduce-only unwind.
        recovery.allow_hedge = false;
        let id = match plan.first_leg {
            BasisVenue::Arcus => ctx.cfg.shm_book_feed.arcus_exchange_id,
            BasisVenue::Hyperliquid => ctx.cfg.shm_book_feed.hl_exchange_id,
        };
        let local = shm
            .and_then(|feed| feed.inner.read_exchange(id))
            .and_then(|b| {
                NormalizedLegBook::from_l1(
                    b.source_ms,
                    b.feeder_receipt_ms?,
                    b.bid_px,
                    b.bid_sz,
                    b.ask_px,
                    b.ask_sz,
                )
                .ok()
            })
            .filter(fresh);
        refreshed_first = if let Some(local) = local {
            local
        } else {
            let read = fetch_protection_book(ctx, plan.first_leg);
            tokio::time::timeout(Duration::from_millis(first_age), read)
                .await
                .ok()
                .and_then(Result::ok)
                .filter(fresh)
                .context("no valid sequential recovery book for the filled leg; keeping restart barrier armed")?
        };
        &refreshed_first
    };
    let (wall_ns, mono_ns) = clock_pair();
    let now = wall_ns / 1_000_000;
    // Only the exposed leg's book is needed to price a protective unwind.
    let hedge_touch = (recovery.allow_hedge
        && both_refreshed
        && remaining_ns() > 0
        && is_fresh_leg_book(hedge, now, hedge_age, ctx.cfg.max_venue_clock_skew_ms))
    .then_some(if plan.hedge_leg_is_buy {
        hedge.ask_px
    } else {
        hedge.bid_px
    });
    let elapsed_ms = i64::try_from(elapsed().div_ceil(1_000_000)).unwrap_or(i64::MAX);
    let decision = plan_sequential_leg2_at_touch(
        ctx.cfg,
        plan,
        filled,
        price,
        (first.bid_px, first.ask_px),
        hedge_touch,
        elapsed_ms,
    );
    let first_deadline = quote_deadline_ns(first, first_age, skew, wall_ns, mono_ns);
    recovery.submit_before_ns = if matches!(
        decision,
        SequentialLeg2Decision::DispatchBoundedHedge { .. }
    ) {
        deadline
            .min(first_deadline)
            .min(quote_deadline_ns(hedge, hedge_age, skew, wall_ns, mono_ns))
    } else {
        first_deadline
    };
    if first_refreshed {
        recovery.last_first = Some(first.clone());
    }
    Ok(decision)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_deadline_uses_earlier_source_or_receipt_expiry_at_submillisecond_precision() {
        let mut book = NormalizedLegBook::from_l1(
            990,
            1_000,
            Decimal::ONE,
            Decimal::ONE,
            Decimal::TWO,
            Decimal::ONE,
        )
        .unwrap();
        let local_mono = 10_000_u64;
        // At 1009.75ms a source of 990ms with 15ms maximum age and 4ms skew
        // becomes invalid in 0.25ms, despite the recent receipt.
        let wall = 1_009_750_000;
        assert_eq!(
            quote_deadline_ns(&book, 15, 4, wall, local_mono),
            local_mono + 250_000
        );
        book.source_ms = 1_009;
        book.receipt_ms = 995;
        assert_eq!(
            quote_deadline_ns(&book, 15, 4, wall, local_mono),
            local_mono + 1_250_000
        );
    }
}
