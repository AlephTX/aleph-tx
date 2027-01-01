use super::super::live_exec::{LiveExecCtx, LiveLegOrder};
use super::{ExecutionJournalRecord, LighterStopTrace, SequentialLeg};
use crate::execution::journal::{ExecutionJournal, LighterPreSubmitStage};
use aleph_domain::{Clock, JournalNs};
use aleph_exec::DispatchedOrder;
use anyhow::Result;

impl LighterStopTrace {
    pub(in super::super) fn finish_pre_submit(
        &self,
        ctx: &mut LiveExecCtx<'_>,
        order: &LiveLegOrder<'_>,
        mut dispatched: DispatchedOrder,
    ) -> Result<()> {
        let terminal = ExecutionJournalRecord::IntentTerminal {
            client_id: order.client_id.to_owned(),
            order_id: None,
            status: "pre_submit_failed".to_owned(),
            filled_qty: "0".to_owned(),
            avg_price: None,
            journal_ns: JournalNs(ctx.clock.now_unix_ns()),
            positions: Some(ctx.engine.position_audit()),
        };
        if self
            .record_pre_submit(ctx.journal, order.leg, &terminal)
            .is_err()
        {
            // Drop would silently free the reservation after a failed write.
            let _ = dispatched.disarm_guard();
            tracing::error!(leg = ?order.leg, "pre-submit terminal not persisted; reservation held");
            anyhow::bail!("pre-submit terminal not persisted; reservation held");
        }
        let _ = dispatched.release_terminal("pre_submit_not_sent");
        Ok(())
    }

    pub(super) fn record_pre_submit(
        &self,
        journal: &mut ExecutionJournal,
        leg: SequentialLeg,
        record: &ExecutionJournalRecord,
    ) -> Result<()> {
        if !self.during_shutdown || leg != SequentialLeg::Lighter {
            return journal.append(record);
        }
        // Only locally selected labels can cross into the durable record.
        // In particular a dynamic error cannot impersonate the tracker.
        let stage = match self.stage {
            Some("position_read") => LighterPreSubmitStage::PositionRead,
            Some("tracker_reconciliation") => LighterPreSubmitStage::TrackerReconciliation,
            Some("signed_journal") => LighterPreSubmitStage::SignedJournal,
            _ => LighterPreSubmitStage::OrderPreSubmit,
        };
        journal.append_lighter_stop_failure(record, stage)
    }
}
