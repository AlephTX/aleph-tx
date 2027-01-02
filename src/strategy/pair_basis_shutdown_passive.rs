//! Carry the shared stop fences across passive cancellation, terminal reads
//! and reduce-only settlement. Never infer a terminal order from a cancel.
use super::{PairBasisCoordinator, ShutdownBudget, SweepFences};
use crate::order_budget::rest_load::StopOrderTrace;
use crate::runtime::venue_port::{VenueKind, VenueOrderReq, VenueOrderResult, VenuePort};
use crate::strategy::pair_basis::PairStepOutcome;
use crate::strategy::pair_basis::dispatch;
use aleph_exec::journal::ExecutionJournalRecord as Record;
use anyhow::Result;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DRAIN_WAKE_MS: u64 = 20;

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub(in crate::strategy::pair_basis) fn passive_sweep(&self) -> Arc<SweepFences> {
        let state = &self.shutdown_state;
        state
            .passive
            .as_ref()
            .unwrap_or(&state.prior_passive)
            .clone()
    }

    pub(crate) fn inherit_passive_limits(&self, budget: &mut ShutdownBudget) {
        self.shutdown_state.prior_passive.apply(budget);
    }

    pub(in crate::strategy::pair_basis) fn passive_limit(
        &mut self,
        fences: &SweepFences,
        first: VenueKind,
        second: VenueKind,
    ) -> Option<VenueKind> {
        let venue = if fences.blocked(first) {
            first
        } else if self.shutdown_state.passive.is_none() && fences.blocked(second) {
            second
        } else {
            return None;
        };
        self.halt_uncertain();
        self.shutdown_state.unverified = true;
        Some(venue)
    }

    #[cfg(test)]
    pub(crate) async fn drain_active_passive_exit_for_shutdown(
        &mut self,
        now_ms_fn: &impl Fn() -> u64,
        until: Instant,
    ) -> Result<Option<PairStepOutcome>> {
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
        self.drain_active_passive_exit_for_shutdown_in(now_ms_fn, until, &mut budget)
            .await
    }

    pub(crate) async fn drain_active_passive_exit_for_shutdown_in(
        &mut self,
        now_ms_fn: &impl Fn() -> u64,
        until: Instant,
        budget: &mut ShutdownBudget,
    ) -> Result<Option<PairStepOutcome>> {
        if !self.has_active_passive_exit() {
            return Ok(None);
        }
        self.inherit_passive_limits(budget);
        let until = until.min(budget.write_until);
        let fences = Arc::new(SweepFences::for_preparation(budget));
        self.shutdown_state.passive = Some(fences.clone());
        // Do not poll an already expired drain, including its first cancel.
        let res = if ShutdownBudget::mono_now() >= until {
            Err(anyhow::anyhow!("passive shutdown deadline"))
        } else {
            tokio::time::timeout_at(until.into(), self.run_passive_drain(now_ms_fn, until))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("passive shutdown timeout")))
        };
        self.shutdown_state.passive = None;
        fences.apply(budget);
        if res.is_err() || matches!(res, Ok(Some(PairStepOutcome::HaltedUncertain { .. }))) {
            self.halt_uncertain();
            self.shutdown_state.unverified = true;
        }
        res
    }

    /// Gracefully cancel, verify terminal settlement, journal, and hedge any resting non-blocking
    /// passive exit before shutdown flatten/verification runs (failing closed on timeout).
    async fn run_passive_drain(
        &mut self,
        now_ms_fn: &impl Fn() -> u64,
        until: Instant,
    ) -> Result<Option<PairStepOutcome>> {
        while self.active_passive_exit.is_some() {
            let res = self
                .step_active_passive_exit_inner(
                    now_ms_fn,
                    &|| 0,
                    Some("alo_shutdown_drain"),
                    Some(until),
                    None,
                )
                .await;
            if self.active_passive_exit.is_none() {
                self.log_route(&res);
                return res.map(Some);
            }
            let _ = res?;
            let now = Instant::now();
            if now < until {
                let wake = self.next_passive_wake_at().unwrap_or(until).min(until);
                let sleep = wake
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(DRAIN_WAKE_MS));
                if !sleep.is_zero() {
                    tokio::time::sleep(sleep).await;
                }
            }
        }
        Ok(None)
    }
}

impl SweepFences {
    /// Passive settlement and manual recovery share the same write fence.
    /// Refuse changed orders before journaling and leave contradictory
    /// receipts unresolved, even when the venue also reports a throttle.
    pub(in crate::strategy::pair_basis) async fn submit_fenced_reduction(
        &self,
        port: &dyn VenuePort,
        req: &VenueOrderReq,
        now_ms: u64,
        mut journal: impl FnMut(Record) -> Result<()> + Send,
    ) -> Result<VenueOrderResult> {
        let venue = port.spec().venue;
        anyhow::ensure!(
            req.reduce_only
                && req.tif == crate::runtime::venue_port::OrderTimeInForce::Ioc
                && req.qty > rust_decimal::Decimal::ZERO
                && req.limit_price > rust_decimal::Decimal::ZERO
                && !req.client_order_id.is_empty(),
            "invalid shutdown reduction"
        );
        let watch = StopOrderTrace::new(None, false, venue == VenueKind::Arcus);
        let mut evidence = dispatch::ShutdownEvidence {
            trace: &watch,
            prepared: None,
            reported_average: None,
            reported_fill: rust_decimal::Decimal::ZERO,
            inconsistent: false,
            limited: false,
        };
        // Only these two callers lack the coordinator's StopOrder callback.
        // Keep its typed pre-send abort intact for ordinary portfolio stops.
        let checked = |record: Record| {
            if let Record::IntentPendingCreate { price, .. } = &record {
                dispatch::check_shutdown_limit(req.is_buy, req.limit_price, price.parse()?)?;
            }
            journal(record)
        };
        let out = self
            .run_watched(
                venue,
                &watch,
                dispatch::submit_observed(port, req, now_ms, true, checked, Some(&mut evidence)),
            )
            .await;
        if evidence.limited {
            self.latch(venue);
            anyhow::bail!("shutdown reduction rate limited");
        }
        out
    }
}
