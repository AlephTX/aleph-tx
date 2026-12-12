//! Orphan unwind chain driver separated from `live_exec.rs` to keep module size bounded.

use super::ShmBookFeed;
use super::hl_fill_telemetry::{
    AsyncHlRestFillPoller, drain_pending_hl_fills_on_shutdown, drain_pending_lighter_fills,
};
use super::latency_summary::emit_latency_histogram_summary;
use super::live_exec::{
    LiveExecCtx, LiveLegOrder, estimate_leg_fee_usd, execute_live_leg_with_telemetry,
};
use super::telemetry::PostFillMarkoutTracker;
use super::venues::{LiveHandles, fetch_live_books};
use crate::daily_loss::DailyLossGuard;
use crate::runtime::live_gateway::LiveVenueGateway;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialAction, SequentialLeg, SequentialLegTerminalInput,
};
use crate::telemetry_sink::basis::BasisTelemetry;
use aleph_domain::{Clock, SystemClock};
use aleph_exec::ExecutionIntentKind;
use anyhow::Result;
use rust_decimal::Decimal;

#[allow(clippy::too_many_arguments)]
pub(super) async fn settle_markout_post_fill(
    tracker: &mut PostFillMarkoutTracker,
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &LiveHandles,
    cfg: &EntropyLighterConfig,
    clock: &SystemClock,
    markout_path: Option<&std::path::PathBuf>,
    order_req: &LiveLegOrder<'_>,
    oid: Option<&str>,
    done_ms: u64,
    filled_qty: Decimal,
    avg_px: Decimal,
    prev_books: (NormalizedLegBook, NormalizedLegBook),
) -> (NormalizedLegBook, NormalizedLegBook) {
    if filled_qty > Decimal::ZERO && avg_px > Decimal::ZERO {
        let venue_fill = handles.ws.resolve_venue_fill_ms(
            order_req.leg,
            order_req.client_id,
            oid,
            order_req.is_buy,
            filled_qty,
        );
        tracker.record_if_filled_with_venue(
            cfg,
            order_req.client_id,
            order_req.leg,
            order_req.is_buy,
            order_req.reduce_only,
            done_ms,
            venue_fill,
            filled_qty,
            avg_px,
            &prev_books.0,
            &prev_books.1,
            markout_path,
        );
    }
    let Ok(post) = fetch_live_books(shm_feed, handles, cfg, done_ms, clock).await else {
        return prev_books;
    };
    tracker.poll_and_emit(
        clock.now_unix_ms(),
        &post.books.0,
        post.lighter_has_source_time.then_some(&post.books.1),
        markout_path,
    );
    post.books
}

/// Conservative reference price for a leg from live BBOs (touch maxed with mid).
///
/// Fails closed to [`Decimal::MAX`] on empty, one-sided, inverted/crossed books, or `Decimal`
/// overflow so [`conservative_projected_exposure_usd`] rejects exposure undervaluation.
#[must_use]
pub(in crate::runtime::runners) fn leg_book_ref_px(
    leg: SequentialLeg,
    is_buy: bool,
    primary_book: &NormalizedLegBook,
    lighter_book: &NormalizedLegBook,
) -> Decimal {
    let book = match leg {
        SequentialLeg::Entropy => primary_book,
        SequentialLeg::Lighter => lighter_book,
    };
    if book.bid_px <= Decimal::ZERO || book.ask_px <= Decimal::ZERO || book.bid_px > book.ask_px {
        return Decimal::MAX;
    }
    let touch = if is_buy { book.ask_px } else { book.bid_px };
    let mid = book
        .bid_px
        .checked_add(book.ask_px)
        .map_or(Decimal::MAX, |sum| sum / Decimal::TWO);
    touch.max(mid)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_live_orphan_unwind(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    daily_loss: &DailyLossGuard,
    shm_feed: &mut Option<super::ShmBookFeed>,
    markout_tracker: &mut PostFillMarkoutTracker,
    markout_path: Option<&std::path::PathBuf>,
    telemetry: Option<&BasisTelemetry>,
    mut action: SequentialAction,
    mut books: (NormalizedLegBook, NormalizedLegBook),
) -> Result<()> {
    for _ in 0..=cfg.orphan_unwind.max_retries + 1 {
        let SequentialAction::DispatchOrphanUnwind {
            leg,
            client_id,
            is_buy,
            qty,
            limit_price: px,
            time_in_force,
            reduce_only,
            ..
        } = action
        else {
            break;
        };
        let req = LiveLegOrder {
            leg,
            client_id: &client_id,
            is_buy,
            qty,
            limit_price: px,
            ref_px: leg_book_ref_px(leg, is_buy, &books.0, &books.1),
            reduce_only,
            intent_kind: if reduce_only {
                ExecutionIntentKind::ReduceOnlyExit
            } else {
                ExecutionIntentKind::EmergencyHedge
            },
            time_in_force,
            now_ms: ctx.clock.now_unix_ms(),
            daily_loss_breached: daily_loss.risk_scale() <= 0.0,
        };
        let (filled, avg_px, oid, status) =
            execute_live_leg_with_telemetry(ctx, &req, None, telemetry).await?;
        let done_ms = ctx.clock.now_unix_ms();
        let now_mono = ctx.clock.now_monotonic_ns().0;
        let done_mono_ns = now_mono.saturating_sub(ctx.started_mono_ns);
        books = settle_markout_post_fill(
            markout_tracker,
            shm_feed,
            ctx.handles,
            cfg,
            ctx.clock,
            markout_path,
            &req,
            oid.as_deref(),
            done_ms,
            filled,
            avg_px,
            books,
        )
        .await;
        let fee_px = if avg_px > Decimal::ZERO { avg_px } else { px };
        let fee = estimate_leg_fee_usd(cfg, leg, reduce_only, time_in_force, filled, fee_px);
        action = ctx
            .engine
            .on_orphan_unwind_terminal(SequentialLegTerminalInput {
                now_ms: done_ms,
                mono_ns: done_mono_ns,
                client_id: &client_id,
                venue_order_id: oid.as_deref(),
                filled_qty: filled,
                avg_fill_px: avg_px,
                fee_usd: fee,
                status_label: &status,
                entropy_book: &books.0,
                lighter_book: &books.1,
                daily_loss,
            })?;
    }
    resolve_orphan_tail(action)
}

/// Emit shutdown latency summary, drain pending fill telemetry, and shut down gateway/sink.
pub(super) async fn finish_live_shutdown_resources(
    runner_name: &str,
    hl_coin: &str,
    handles: &LiveHandles,
    clock: &SystemClock,
    gateway: LiveVenueGateway<SystemClock>,
    telemetry: Option<BasisTelemetry>,
    hl_fill_poller: &mut AsyncHlRestFillPoller,
) {
    emit_latency_histogram_summary(
        runner_name,
        hl_coin,
        "shutdown",
        gateway.latency_histogram(),
    );
    if let Some(ref sink) = telemetry {
        drain_pending_lighter_fills(sink, handles.ws.lighter_ws.as_ref(), clock.now_unix_ms())
            .await;
        drain_pending_hl_fills_on_shutdown(sink, handles, clock, hl_fill_poller).await;
    }
    gateway.shutdown().await;
    if let Some(sink) = telemetry {
        sink.stopped().await;
    }
}

/// Fail closed on any follow-up the orphan unwind chain leaves behind, so no engine
/// variant (notably `HaltAndFlatten`) is silently dropped.
pub(super) fn resolve_orphan_tail(action: SequentialAction) -> Result<()> {
    match action {
        SequentialAction::Hold { reason } => {
            tracing::debug!(reason, "orphan unwind chain settled");
            Ok(())
        }
        SequentialAction::HaltAndFlatten { reason, .. } => {
            anyhow::bail!("HaltAndFlatten triggered ({reason})");
        }
        other => anyhow::bail!("unexpected action after orphan unwind chain: {other:?}"),
    }
}

#[cfg(test)]
mod leg_book_ref_px_tests {
    use super::*;
    use crate::runtime::live_dispatch::conservative_projected_exposure_usd;

    fn mk_book(bid: i64, ask: i64) -> NormalizedLegBook {
        NormalizedLegBook {
            source_ms: 1_000,
            receipt_ms: 1_000,
            bid_px: Decimal::from(bid),
            bid_sz: Decimal::ONE,
            ask_px: Decimal::from(ask),
            ask_sz: Decimal::ONE,
            bids: Vec::new(),
            asks: Vec::new(),
        }
    }

    #[test]
    fn leg_book_ref_px_fails_closed_on_empty_one_sided_or_crossed_books() {
        let healthy = mk_book(100, 102);
        assert_eq!(
            leg_book_ref_px(SequentialLeg::Entropy, true, &healthy, &healthy),
            Decimal::from(102)
        );
        assert_eq!(
            leg_book_ref_px(SequentialLeg::Lighter, false, &healthy, &healthy),
            Decimal::from(101)
        );
        for bad in [
            mk_book(0, 0),
            mk_book(200, 0),
            mk_book(0, 200),
            mk_book(205, 200),
        ] {
            for is_buy in [true, false] {
                let ref_px = leg_book_ref_px(SequentialLeg::Entropy, is_buy, &bad, &healthy);
                assert_eq!(ref_px, Decimal::MAX);
                assert!(
                    conservative_projected_exposure_usd(
                        Decimal::ZERO,
                        Decimal::from(10),
                        Decimal::ONE,
                        ref_px,
                    )
                    .is_infinite()
                );
            }
        }
    }
}
