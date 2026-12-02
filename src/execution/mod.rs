//! Layer 3 venue-agnostic shared execution core.
pub mod dms;
#[cfg(test)]
mod invariants;
pub mod journal;
pub mod oms;
pub mod risk_pipeline;
pub mod types;

pub use dms::{CancelLeaseSupervisor, DmsTrackStatus, TrackLeaseRegistration};
pub use journal::{
    ExecutionJournal, ExecutionJournalRecord, JournalRestartSummary, ReconciledRecovery,
    TurnoverPositionAudit, TurnoverSessionContext, epoch_sidecar_path,
};
pub use oms::{
    HedgeDemand, OmsError, OmsEventOutcome, OmsFill, OmsOrder, OmsOrderIdRef, OmsOrderState,
    OmsRejectedRequest, OmsSide, OmsTimeInForce, PendingFillCoverage, UnifiedOms,
};
pub use risk_pipeline::{
    DefensiveMode, ExecutionIntentKind, PreTradeRiskPipeline, RiskBlockReason, RiskCheckInput,
    RiskVerdict,
};
pub use types::{
    ArcusClientOrderId, HyperliquidCloid, InstrumentId, JournalNs, LatencyStage, LatencyTrace,
    LighterClientOrderIndex, MonotonicNs, ReceiptNs, SourceNs, VenueId, VenueMarketId,
};
