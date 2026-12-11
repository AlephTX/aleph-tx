//! Structured 6-stage `LatencyHistogram6` summary emission for live basis runners.

use aleph_domain::{LatencyHistogram6, PipelineLatencyStage};

/// Emit per-stage percentile summaries (`us`) for all non-empty stages of `hist`.
/// Returns the number of populated stages emitted.
pub(in crate::runtime::runners) fn emit_latency_histogram_summary(
    runner: &str,
    coin: &str,
    trigger: &str,
    hist: &LatencyHistogram6,
) -> usize {
    let mut emitted = 0_usize;
    for (stage, summary) in PipelineLatencyStage::ALL
        .into_iter()
        .zip(hist.snapshot_all())
    {
        if summary.count == 0 {
            continue;
        }
        emitted += 1;
        tracing::info!(
            runner,
            coin,
            trigger,
            stage = stage.as_str(),
            count = summary.count,
            p50_us = summary.p50_us,
            p95_us = summary.p95_us,
            p99_us = summary.p99_us,
            p99_9_us = summary.p99_9_us,
            max_us = summary.max_us,
            mean_us = summary.mean_us,
            "pipeline_latency_histogram"
        );
    }
    emitted
}

#[cfg(test)]
mod tests {
    use super::*;
    use aleph_domain::{LatencyTrace, MonotonicNs, ReceiptNs};

    #[test]
    fn empty_histogram_emits_zero_stages_and_populated_trace_emits_all_six() {
        let hist = LatencyHistogram6::new();
        assert_eq!(
            emit_latency_histogram_summary("entropy_lighter_basis", "NVDA", "heartbeat", &hist),
            0
        );

        let mut trace = LatencyTrace::new();
        trace.set_feed_receipt(ReceiptNs(1_000));
        trace.set_strategy_decision(MonotonicNs(11_000));
        trace.set_risk_admitted(MonotonicNs(16_000));
        trace.set_signed(MonotonicNs(36_000));
        trace.set_wire_sent(MonotonicNs(46_000));
        trace.set_venue_ack(MonotonicNs(546_000));
        hist.record_trace(&trace);

        assert_eq!(
            emit_latency_histogram_summary("entropy_lighter_basis", "NVDA", "shutdown", &hist),
            6
        );
    }
}
