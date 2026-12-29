//! Shared lifecycle, heartbeat, latency summary, and trait-based runner skeleton
//! converging `entropy_lighter`, `arcus_lighter`, and `arcus_rh` sequential basis routes.

pub(in crate::runtime::runners) use super::entropy_lighter::latency_summary::emit_latency_histogram_summary;
#[cfg(test)]
use super::entropy_lighter::owned_positions::OwnedPositions;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::panic_guard::{LiveLoopPanic, catch_unwind_result};
use aleph_domain::{Clock, LatencyHistogram6};
use anyhow::Result;
use async_trait::async_trait;
use futures::FutureExt;
use std::future::Future;
use std::time::Duration;

/// Structured per-runner heartbeat snapshot emitted on a fixed cadence.
#[derive(Debug, Clone)]
pub struct SequentialHeartbeatSnapshot {
    pub runner: &'static str,
    pub symbol: String,
    pub primary_pos: f64,
    pub hedge_pos: f64,
    pub equity_usd: f64,
    pub open_orders: usize,
    pub fills_total: u64,
    pub halted: bool,
}

/// Cadence tracker emitting structured heartbeats alongside 6-stage [`LatencyHistogram6`] percentiles.
#[derive(Debug, Default)]
pub struct SequentialHeartbeatCadence {
    last_emitted_ms: u64,
}

impl SequentialHeartbeatCadence {
    pub fn emit_if_due(
        &mut self,
        now_ms: u64,
        interval_ms: u64,
        snap: &SequentialHeartbeatSnapshot,
        hist: &LatencyHistogram6,
    ) -> bool {
        if now_ms.saturating_sub(self.last_emitted_ms) < interval_ms {
            return false;
        }
        self.last_emitted_ms = now_ms;
        tracing::info!(
            runner = snap.runner,
            symbol = %snap.symbol,
            primary_pos = snap.primary_pos,
            hedge_pos = snap.hedge_pos,
            equity_usd = snap.equity_usd,
            open_orders = snap.open_orders,
            fills_total = snap.fills_total,
            halted = snap.halted,
            "sequential_runner_heartbeat"
        );
        emit_latency_histogram_summary(snap.runner, &snap.symbol, "heartbeat", hist);
        true
    }
}

/// Control decision returned after each [`SequentialPairAdapter::step_tick`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SequentialTickControl {
    Continue,
    Shutdown { reason: String },
}

/// Venue-agnostic adapter contract for converged sequential-basis live/shadow runners.
#[async_trait]
pub trait SequentialPairAdapter: Send {
    fn runner_name(&self) -> &'static str;
    fn symbol_label(&self) -> &str;
    fn poll_interval_ms(&self) -> u64;
    fn heartbeat_interval_ms(&self) -> u64 {
        60_000
    }
    fn latency_histogram(&self) -> &LatencyHistogram6;
    fn heartbeat_snapshot(&self) -> SequentialHeartbeatSnapshot;

    async fn step_tick(&mut self, now_ms: u64) -> Result<SequentialTickControl>;
    async fn clean_shutdown(&mut self, reason: &str, now_ms: u64) -> Result<()>;
}

/// Unified panic-safe, signal-responsive sequential runner loop shared across routes.
pub async fn run_sequential_loop<A: SequentialPairAdapter, C: Clock>(
    adapter: &mut A,
    clock: &C,
    shutdown: impl Future<Output = &'static str>,
    max_ticks: Option<u64>,
) -> Result<String> {
    let runner = adapter.runner_name();
    let latch = ShutdownLatch::new();
    catch_unwind_result(runner, &latch, async {
        tokio::pin!(shutdown);
        let mut cadence = SequentialHeartbeatCadence::default();
        let mut ticks = 0_u64;
        let stop_reason = loop {
            if let Some(sig) = shutdown.as_mut().now_or_never() {
                if sig == "live_loop_panic" {
                    return Err(anyhow::Error::new(LiveLoopPanic {
                        runner,
                        payload: "background thread panic intercepted".to_owned(),
                    }));
                }
                break sig.to_owned();
            }
            if max_ticks.is_some_and(|max| ticks >= max) {
                break "max_ticks".to_owned();
            }
            ticks = ticks.saturating_add(1);
            let now_ms = clock.now_unix_ms();
            match adapter.step_tick(now_ms).await? {
                SequentialTickControl::Continue => {}
                SequentialTickControl::Shutdown { reason } => break reason,
            }
            let snap = adapter.heartbeat_snapshot();
            cadence.emit_if_due(
                now_ms,
                adapter.heartbeat_interval_ms(),
                &snap,
                adapter.latency_histogram(),
            );
            let poll_ms = adapter.poll_interval_ms().max(1);
            tokio::select! {
                biased;
                sig = &mut shutdown => {
                    if sig == "live_loop_panic" {
                        return Err(anyhow::Error::new(LiveLoopPanic {
                            runner,
                            payload: "background thread panic intercepted".to_owned(),
                        }));
                    }
                    break sig.to_owned();
                }
                _ = tokio::time::sleep(Duration::from_millis(poll_ms)) => {}
            }
        };
        let end_ms = clock.now_unix_ms();
        emit_latency_histogram_summary(
            runner,
            adapter.symbol_label(),
            "shutdown",
            adapter.latency_histogram(),
        );
        adapter.clean_shutdown(&stop_reason, end_ms).await?;
        Ok(stop_reason)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use aleph_domain::VirtualClock;

    struct MockSequentialPairAdapter {
        ticks: u64,
        shutdown_called: Option<String>,
        hist: LatencyHistogram6,
        owned: OwnedPositions,
    }

    #[async_trait]
    impl SequentialPairAdapter for MockSequentialPairAdapter {
        fn runner_name(&self) -> &'static str {
            "mock_sequential"
        }
        fn symbol_label(&self) -> &str {
            "NVDA"
        }
        fn poll_interval_ms(&self) -> u64 {
            1
        }
        fn latency_histogram(&self) -> &LatencyHistogram6 {
            &self.hist
        }
        fn heartbeat_snapshot(&self) -> SequentialHeartbeatSnapshot {
            SequentialHeartbeatSnapshot {
                runner: self.runner_name(),
                symbol: self.symbol_label().to_owned(),
                primary_pos: 0.0,
                hedge_pos: 0.0,
                equity_usd: 1_000.0,
                open_orders: 0,
                fills_total: self.ticks,
                halted: false,
            }
        }
        async fn step_tick(&mut self, _now_ms: u64) -> Result<SequentialTickControl> {
            self.ticks += 1;
            let _ = &self.owned;
            Ok(SequentialTickControl::Continue)
        }
        async fn clean_shutdown(&mut self, reason: &str, _now_ms: u64) -> Result<()> {
            self.shutdown_called = Some(reason.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn sequential_loop_runs_max_ticks_and_executes_clean_shutdown() {
        let mut adapter = MockSequentialPairAdapter {
            ticks: 0,
            shutdown_called: None,
            hist: LatencyHistogram6::new(),
            owned: OwnedPositions::default(),
        };
        let clock = VirtualClock::new(1_700_000_000_000);
        let stop = run_sequential_loop(&mut adapter, &clock, std::future::pending(), Some(3))
            .await
            .unwrap();
        assert_eq!(stop, "max_ticks");
        assert_eq!(adapter.ticks, 3);
        assert_eq!(adapter.shutdown_called.as_deref(), Some("max_ticks"));
    }

    #[tokio::test]
    async fn sequential_loop_converts_live_loop_panic_signal_to_error() {
        let mut adapter = MockSequentialPairAdapter {
            ticks: 0,
            shutdown_called: None,
            hist: LatencyHistogram6::new(),
            owned: OwnedPositions::default(),
        };
        let clock = VirtualClock::new(1_700_000_000_000);
        let err = run_sequential_loop(&mut adapter, &clock, async { "live_loop_panic" }, None)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<LiveLoopPanic>().is_some());
        assert!(adapter.shutdown_called.is_none());
    }
}
