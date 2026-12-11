//! Layer 3 venue-agnostic shared execution core.

pub mod dms;
pub mod dst;
pub mod gateway;
pub mod journal;
pub mod oms;
pub mod risk_pipeline;
pub mod typestate;

pub use aleph_domain::{
    ArcusClientOrderId, Bps, CancelLeasePolicy, Clock, HdrHistogram, HistogramSummary,
    HyperliquidCloid, InstrumentId, JournalNs, LatencyHistogram6, LatencyStage, LatencyTrace,
    LighterClientOrderIndex, MonotonicNs, PipelineLatencyStage, PriceTicks, ReceiptNs,
    RejectEffect, SizeLots, SourceNs, StageHistogram, SystemClock, VenueId, VenueMarketId,
    VirtualClock,
};
pub use dms::{
    ARCUS_MAX_DAILY_DMS_FIRES_HARD, CancelLeasePreset, CancelLeaseSupervisor,
    DEFAULT_MAX_DAILY_DMS_FIRES, DmsTrackStatus, TrackLeaseRegistration,
};
pub use dst::{
    DstConfig, DstFaultCounts, DstReport, DstRng, DstSweepReport, fnv1a64, run_dst_seed_sweep,
    run_dst_seed_sweep_with_cross_day, run_dst_simulation,
};
pub use gateway::{
    CancelAck, GatewayError, OrderSubmitAck, OrderSubmitRequest, ReconcileSnapshot, SimFaultHook,
    SimRestingOrder, SimVenueGateway, VenueGateway,
};
pub use journal::{
    ExecutionJournal, ExecutionJournalRecord, JournalRestartSummary, ReconciledRecovery,
    TornJournalTail, TurnoverPositionAudit, TurnoverSessionContext, epoch_sidecar_path,
};
pub use oms::{
    DEFAULT_RETIRED_ORDER_CAPACITY, DEFAULT_TRADE_DEDUP_CAPACITY, HedgeDemand, OmsCreateRequest,
    OmsError, OmsEventOutcome, OmsFill, OmsOrder, OmsOrderIdRef, OmsOrderState, OmsRejectedRequest,
    OmsSide, OmsTimeInForce, PendingCancelDetails, PendingFillCoverage, PendingModifyDetails,
    UnifiedOms,
};
pub use risk_pipeline::{
    DefensiveMode, ExecutionIntentKind, PreTradeRiskPipeline, RiskBlockReason, RiskCheckInput,
    RiskVerdict,
};
pub use typestate::{
    CancelledOrRejected, DispatchedOrder, DraftIntent, ExposureReservationLedger, JournaledIntent,
    ReleaseGuard, RiskReservedIntent,
};
