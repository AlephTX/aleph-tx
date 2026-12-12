//! Consuming Typestate execution pipeline:
//! `DraftIntent -> RiskReservedIntent -> JournaledIntent -> DispatchedOrder`
//! with RAII [`ReleaseGuard`] rollback into [`CancelledOrRejected`] so reservations can
//! never leak or double-release.

use crate::journal::{ExecutionJournal, ExecutionJournalRecord};
use crate::oms::{OmsError, OmsSide, OmsTimeInForce, UnifiedOms};
use crate::risk_pipeline::{
    ExecutionIntentKind, PreTradeRiskPipeline, RiskBlockReason, RiskCheckInput, RiskVerdict,
};
use aleph_domain::{Clock, JournalNs, LatencyTrace, MonotonicNs, SizeLots, VenueId, VenueMarketId};
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Lock-free lot-based exposure ledger paired with [`ReleaseGuard`] to guarantee exposure conservation.
#[derive(Debug)]
pub struct ExposureReservationLedger {
    max_lots: u64,
    reserved_lots: AtomicU64,
}

impl ExposureReservationLedger {
    pub fn new(max_lots: SizeLots) -> Self {
        Self {
            max_lots: max_lots.get(),
            reserved_lots: AtomicU64::new(0),
        }
    }

    pub fn reserved_lots(&self) -> SizeLots {
        SizeLots::new(self.reserved_lots.load(Ordering::Acquire))
    }

    pub fn max_lots(&self) -> SizeLots {
        SizeLots::new(self.max_lots)
    }

    fn try_reserve(self: &Arc<Self>, lots: SizeLots, bypass_cap: bool) -> Option<ReleaseGuard> {
        let delta = lots.get();
        let mut cur = self.reserved_lots.load(Ordering::Acquire);
        loop {
            let next = cur.checked_add(delta)?;
            if !bypass_cap && next > self.max_lots {
                return None;
            }
            match self.reserved_lots.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ReleaseGuard {
                        ledger: Arc::clone(self),
                        lots,
                        active: true,
                    });
                }
                Err(observed) => cur = observed,
            }
        }
    }

    fn release(&self, lots: SizeLots) {
        let delta = lots.get();
        if delta == 0 {
            return;
        }
        let prev = self.reserved_lots.fetch_sub(delta, Ordering::AcqRel);
        debug_assert!(
            prev >= delta,
            "exposure ledger underflow: prev={prev} delta={delta}"
        );
    }
}

/// Linear RAII reservation guard: ensures a reserved lot allocation is released at most once,
/// either explicitly via transition/release or automatically on early drop.
#[derive(Debug)]
pub struct ReleaseGuard {
    ledger: Arc<ExposureReservationLedger>,
    lots: SizeLots,
    active: bool,
}

impl ReleaseGuard {
    pub fn lots(&self) -> SizeLots {
        self.lots
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Release the reservation once and disarm `Drop`.
    pub fn release_now(mut self) -> SizeLots {
        if self.active {
            self.active = false;
            self.ledger.release(self.lots);
            self.lots
        } else {
            SizeLots::ZERO
        }
    }

    fn disarm(&mut self) -> SizeLots {
        if self.active {
            self.active = false;
            self.lots
        } else {
            SizeLots::ZERO
        }
    }
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.ledger.release(self.lots);
        }
    }
}

/// Terminal proof returned when an intent is aborted, rejected, or retired after terminal OMS state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelledOrRejected {
    pub client_id: String,
    pub reason: String,
    pub released_lots: SizeLots,
}

/// Stage 1: Unvalidated execution intent before pre-trade risk and ledger reservation.
#[derive(Debug, Clone)]
pub struct DraftIntent {
    pub client_id: String,
    pub venue_id: VenueId,
    pub market_id: VenueMarketId,
    pub side: OmsSide,
    pub time_in_force: OmsTimeInForce,
    pub reduce_only: bool,
    pub price: Decimal,
    pub qty: Decimal,
    pub lots: SizeLots,
    pub intent_kind: ExecutionIntentKind,
    pub projected_exposure_usd: f64,
    pub trace: LatencyTrace,
}

impl DraftIntent {
    /// Admit `self` through [`PreTradeRiskPipeline`] and acquire a [`ReleaseGuard`] on `ledger`.
    pub fn reserve_risk<C: Clock>(
        mut self,
        risk: &mut PreTradeRiskPipeline,
        ledger: &Arc<ExposureReservationLedger>,
        daily_loss_breached: bool,
        dms_valid: bool,
        rate_budget_allowed: bool,
        clock: &C,
    ) -> Result<RiskReservedIntent, (CancelledOrRejected, RiskBlockReason)> {
        let now_mono = clock.now_monotonic_ns();
        let verdict = risk.evaluate(&RiskCheckInput {
            intent: self.intent_kind,
            monotonic_ns: now_mono,
            projected_exposure_usd: self.projected_exposure_usd,
            daily_loss_breached,
            dms_valid,
            rate_budget_allowed,
        });
        if let RiskVerdict::Blocked(reason) = verdict {
            return Err((
                CancelledOrRejected {
                    client_id: self.client_id,
                    reason: format!("risk_blocked:{reason:?}"),
                    released_lots: SizeLots::ZERO,
                },
                reason,
            ));
        }
        let Some(guard) = ledger.try_reserve(self.lots, self.intent_kind.is_exempt()) else {
            return Err((
                CancelledOrRejected {
                    client_id: self.client_id,
                    reason: "ledger_exposure_cap_exceeded".into(),
                    released_lots: SizeLots::ZERO,
                },
                RiskBlockReason::ExposureCapExceeded,
            ));
        };
        self.trace.set_risk_admitted(now_mono);
        Ok(RiskReservedIntent {
            intent: self,
            guard,
            reserved_at: now_mono,
        })
    }
}

/// Stage 2: Risk-admitted intent holding an active [`ReleaseGuard`].
#[derive(Debug)]
pub struct RiskReservedIntent {
    intent: DraftIntent,
    guard: ReleaseGuard,
    reserved_at: MonotonicNs,
}

impl RiskReservedIntent {
    /// The exact intent admitted by the risk pipeline and backed by the reservation.
    pub fn draft(&self) -> &DraftIntent {
        &self.intent
    }

    pub fn reserved_at(&self) -> MonotonicNs {
        self.reserved_at
    }

    pub fn client_id(&self) -> &str {
        &self.intent.client_id
    }

    /// Durably persist `IntentPendingCreate` to `journal`. On failure, rolls back the reservation.
    pub fn journal(
        self,
        journal: &mut ExecutionJournal,
        venue_name: &str,
        journal_ns: JournalNs,
    ) -> Result<JournaledIntent, (CancelledOrRejected, anyhow::Error)> {
        self.journal_with_kind(journal, venue_name, journal_ns, None)
    }

    /// Durably persist `IntentPendingCreate` with an optional `kind` tag. On failure, rolls back.
    pub fn journal_with_kind(
        self,
        journal: &mut ExecutionJournal,
        venue_name: &str,
        journal_ns: JournalNs,
        kind: Option<&str>,
    ) -> Result<JournaledIntent, (CancelledOrRejected, anyhow::Error)> {
        let side_str = match self.intent.side {
            OmsSide::Buy => "BUY",
            OmsSide::Sell => "SELL",
        };
        let record = ExecutionJournalRecord::IntentPendingCreate {
            client_id: self.intent.client_id.clone(),
            venue: venue_name.to_owned(),
            market_id: self.intent.market_id.0,
            side: side_str.to_owned(),
            qty: self.intent.qty.to_string(),
            price: self.intent.price.to_string(),
            journal_ns,
            kind: kind.map(str::to_owned),
        };
        if let Err(err) = journal.append(&record) {
            let released = self.guard.release_now();
            return Err((
                CancelledOrRejected {
                    client_id: self.intent.client_id,
                    reason: "journal_append_failed".into(),
                    released_lots: released,
                },
                err,
            ));
        }
        Ok(JournaledIntent {
            intent: self.intent,
            guard: self.guard,
            journal_ns,
        })
    }

    /// Persist a durable open record via `write_fn` before transitioning to [`JournaledIntent`].
    /// Rolls back the reservation if `write_fn` returns an error.
    pub fn journal_with<F>(
        self,
        journal_ns: JournalNs,
        write_fn: F,
    ) -> Result<JournaledIntent, (CancelledOrRejected, anyhow::Error)>
    where
        F: FnOnce(&DraftIntent) -> anyhow::Result<()>,
    {
        if let Err(err) = write_fn(&self.intent) {
            let released = self.guard.release_now();
            return Err((
                CancelledOrRejected {
                    client_id: self.intent.client_id,
                    reason: "journal_append_failed".into(),
                    released_lots: released,
                },
                err,
            ));
        }
        Ok(JournaledIntent {
            intent: self.intent,
            guard: self.guard,
            journal_ns,
        })
    }

    pub fn abort(self, reason: impl Into<String>) -> CancelledOrRejected {
        let released = self.guard.release_now();
        CancelledOrRejected {
            client_id: self.intent.client_id,
            reason: reason.into(),
            released_lots: released,
        }
    }
}

/// Stage 3: Durably journaled intent ready for OMS registration and gateway dispatch.
#[derive(Debug)]
pub struct JournaledIntent {
    intent: DraftIntent,
    guard: ReleaseGuard,
    journal_ns: JournalNs,
}

impl JournaledIntent {
    pub fn journal_ns(&self) -> JournalNs {
        self.journal_ns
    }

    pub fn draft(&self) -> &DraftIntent {
        &self.intent
    }

    /// Transition into [`DispatchedOrder`] after an external gateway/transport dispatch succeeds,
    /// transferring ownership of the [`ReleaseGuard`] without releasing it.
    pub fn into_dispatched(self, dispatched_at: MonotonicNs) -> DispatchedOrder {
        DispatchedOrder {
            client_id: self.intent.client_id,
            venue_id: self.intent.venue_id,
            market_id: self.intent.market_id,
            guard: self.guard,
            dispatched_at,
        }
    }

    /// Roll back the [`ReleaseGuard`] after a rejected, timed-out, or failed dispatch attempt.
    pub fn rollback(self, reason: impl Into<String>) -> CancelledOrRejected {
        let released = self.guard.release_now();
        CancelledOrRejected {
            client_id: self.intent.client_id,
            reason: reason.into(),
            released_lots: released,
        }
    }

    /// Cancel locally before dispatch via a custom journal callback and release the reservation.
    pub fn cancel_before_dispatch_with<F>(
        self,
        cancel_fn: F,
        reason: impl Into<String>,
    ) -> Result<CancelledOrRejected, anyhow::Error>
    where
        F: FnOnce(&DraftIntent, &str) -> anyhow::Result<()>,
    {
        let reason_str = reason.into();
        cancel_fn(&self.intent, &reason_str)?;
        let released = self.guard.release_now();
        Ok(CancelledOrRejected {
            client_id: self.intent.client_id,
            reason: reason_str,
            released_lots: released,
        })
    }

    /// Register in `UnifiedOms` and advance to [`DispatchedOrder`]. Rolls back reservation on error.
    pub fn dispatch<C: Clock>(
        mut self,
        oms: &mut UnifiedOms,
        clock: &C,
    ) -> Result<DispatchedOrder, Box<(CancelledOrRejected, OmsError)>> {
        let now_mono = clock.now_monotonic_ns();
        self.intent.trace.set_wire_sent(now_mono);
        if let Err(err) = oms.submit_create(crate::oms::OmsCreateRequest {
            client_id: self.intent.client_id.clone(),
            venue_id: self.intent.venue_id,
            market_id: self.intent.market_id,
            side: self.intent.side,
            time_in_force: self.intent.time_in_force,
            reduce_only: self.intent.reduce_only,
            price: self.intent.price,
            qty: self.intent.qty,
            trace: self.intent.trace,
        }) {
            let released = self.guard.release_now();
            return Err(Box::new((
                CancelledOrRejected {
                    client_id: self.intent.client_id,
                    reason: format!("oms_submit_failed:{err}"),
                    released_lots: released,
                },
                err,
            )));
        }
        Ok(DispatchedOrder {
            client_id: self.intent.client_id,
            venue_id: self.intent.venue_id,
            market_id: self.intent.market_id,
            guard: self.guard,
            dispatched_at: now_mono,
        })
    }

    /// Cancel locally before dispatch and record `IntentCancelledLocally` in the journal.
    pub fn cancel_before_dispatch(
        self,
        journal: &mut ExecutionJournal,
        journal_ns: JournalNs,
        reason: impl Into<String>,
    ) -> Result<CancelledOrRejected, anyhow::Error> {
        let reason_str = reason.into();
        journal.append(&ExecutionJournalRecord::IntentCancelledLocally {
            client_id: self.intent.client_id.clone(),
            reason: reason_str.clone(),
            journal_ns,
        })?;
        let released = self.guard.release_now();
        Ok(CancelledOrRejected {
            client_id: self.intent.client_id,
            reason: reason_str,
            released_lots: released,
        })
    }
}

/// Stage 4: Dispatched order tracked in `UnifiedOms`, holding its [`ReleaseGuard`] until terminal release.
#[derive(Debug)]
pub struct DispatchedOrder {
    pub client_id: String,
    pub venue_id: VenueId,
    pub market_id: VenueMarketId,
    guard: ReleaseGuard,
    dispatched_at: MonotonicNs,
}

impl DispatchedOrder {
    pub fn dispatched_at(&self) -> MonotonicNs {
        self.dispatched_at
    }

    pub fn lots(&self) -> SizeLots {
        self.guard.lots()
    }

    /// Release the reservation once `UnifiedOms` confirms the order is terminal with zero
    /// remaining reservation and zero pending fill coverage.
    pub fn finish_terminal(self, oms: &UnifiedOms) -> Result<CancelledOrRejected, Self> {
        let can_release = match oms.get_by_client_id(&self.client_id) {
            Some(o) => {
                o.state.is_terminal()
                    && o.reserved_qty.is_zero()
                    && o.pending_fill_coverage.is_none()
            }
            None => true,
        };
        if !can_release {
            return Err(self);
        }
        let released = self.guard.release_now();
        Ok(CancelledOrRejected {
            client_id: self.client_id,
            reason: "oms_terminal_covered".into(),
            released_lots: released,
        })
    }

    /// Hand off the guard explicitly without releasing on drop (for detached lifecycle management).
    pub fn disarm_guard(&mut self) -> SizeLots {
        self.guard.disarm()
    }

    /// Release the reservation after external reconciliation confirms terminal order completion.
    pub fn release_terminal(self, reason: impl Into<String>) -> CancelledOrRejected {
        let released = self.guard.release_now();
        CancelledOrRejected {
            client_id: self.client_id,
            reason: reason.into(),
            released_lots: released,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oms::OmsOrderIdRef;
    use aleph_domain::VirtualClock;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn draft(cid: &str, lots: u64, exposure_usd: f64) -> DraftIntent {
        DraftIntent {
            client_id: cid.into(),
            venue_id: VenueId::ARCUS,
            market_id: VenueMarketId(15),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price: Decimal::new(10_000, 2),
            qty: Decimal::new(lots as i64, 0),
            lots: SizeLots::new(lots),
            intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
            projected_exposure_usd: exposure_usd,
            trace: LatencyTrace::new(),
        }
    }

    fn temp_journal(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("alephtx_typestate_{name}_{nanos}.jsonl"))
    }

    #[test]
    fn typestate_pipeline_conserves_exposure_across_full_lifecycle() {
        let clk = VirtualClock::new(1_700_000_000_000);
        let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(100)));
        let mut risk = PreTradeRiskPipeline::new(10_000.0).unwrap();
        let jpath = temp_journal("full");
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        journal
            .write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(1))
            .unwrap();
        let mut oms = UnifiedOms::new();

        let reserved = draft("a-0001-000000000001", 25, 2500.0)
            .reserve_risk(&mut risk, &ledger, false, true, true, &clk)
            .unwrap();
        assert_eq!(ledger.reserved_lots(), SizeLots::new(25));

        let journaled = reserved
            .journal(&mut journal, "arcus", JournalNs(2))
            .unwrap();
        let dispatched = journaled.dispatch(&mut oms, &clk).unwrap();
        assert_eq!(ledger.reserved_lots(), SizeLots::new(25));

        // Cannot finish_terminal while OMS order is still PendingCreate.
        let dispatched = dispatched.finish_terminal(&oms).unwrap_err();
        assert_eq!(ledger.reserved_lots(), SizeLots::new(25));

        oms.on_exchange_canceled(
            OmsOrderIdRef::ClientId("a-0001-000000000001"),
            None,
            Some(Decimal::ZERO),
        )
        .unwrap();
        let done = dispatched.finish_terminal(&oms).unwrap();
        assert_eq!(done.released_lots, SizeLots::new(25));
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

        drop(journal);
        let _ = fs::remove_file(&jpath);
        let _ = fs::remove_file(crate::journal::epoch_sidecar_path(&jpath));
    }

    #[test]
    fn drop_and_risk_block_never_leak_or_double_free_reservations() {
        let clk = VirtualClock::new(1_700_000_000_000);
        let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(50)));
        let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();

        // Blocked at risk gate -> 0 lots reserved.
        let (_, reason) = draft("cid-blocked", 10, 5_000.0)
            .reserve_risk(&mut risk, &ledger, false, true, true, &clk)
            .unwrap_err();
        assert_eq!(reason, RiskBlockReason::ExposureCapExceeded);
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

        // Early drop of RiskReservedIntent automatically releases its guard once.
        {
            let reserved = draft("cid-drop", 30, 500.0)
                .reserve_risk(&mut risk, &ledger, false, true, true, &clk)
                .unwrap();
            assert_eq!(ledger.reserved_lots(), SizeLots::new(30));
            drop(reserved);
        }
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

        // Explicit abort releases cleanly.
        let reserved2 = draft("cid-abort", 20, 500.0)
            .reserve_risk(&mut risk, &ledger, false, true, true, &clk)
            .unwrap();
        let aborted = reserved2.abort("strategy_cancelled");
        assert_eq!(aborted.released_lots, SizeLots::new(20));
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);
    }
}
