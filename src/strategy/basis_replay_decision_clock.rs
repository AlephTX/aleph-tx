//! Execution frames may update market evidence and complete pending orders between strategy ticks.
use super::{BasisReplayConfig, NormalizedLegBook, SameKernelPendingOrder};
use crate::strategy::sequential_basis::SequentialLeg;
use anyhow::{Result, ensure};

pub(super) fn is_decision_tick(
    cfg: &BasisReplayConfig,
    previous_ms: u64,
    now_ms: u64,
) -> Result<bool> {
    let Some(period) = cfg.execution_latency.decision_interval_ms else {
        return Ok(true);
    };
    let anchor = cfg.window.warmup_start_ms;
    let period = period.get();
    let next = if previous_ms == 0 {
        anchor
    } else {
        previous_ms.saturating_add(period - (previous_ms - anchor) % period)
    };
    ensure!(
        now_ms <= next,
        "missing decision frame at {next} ms; next available frame is {now_ms} ms"
    );
    Ok(now_ms == next)
}

pub(super) fn validate_arrival(
    cfg: &BasisReplayConfig,
    order: &SameKernelPendingOrder,
    book: &NormalizedLegBook,
    now_ms: u64,
) -> Result<()> {
    if cfg.execution_latency.decision_interval_ms.is_none() {
        return Ok(());
    }
    ensure!(
        order.exec_at_ms == 0 || order.exec_at_ms == now_ms,
        "missing execution frame at {} ms; next available frame is {now_ms} ms",
        order.exec_at_ms
    );
    let max_age = match order.leg {
        SequentialLeg::Entropy => cfg.core.max_primary_book_age_ms,
        SequentialLeg::Lighter => cfg.core.max_hedge_book_age_ms,
    };
    ensure!(
        [book.receipt_ms, book.source_ms]
            .into_iter()
            .all(|t| t > 0 && t <= now_ms && now_ms - t <= max_age),
        "no fresh as-of {:?} book for execution at {now_ms} ms",
        order.leg
    );
    Ok(())
}
