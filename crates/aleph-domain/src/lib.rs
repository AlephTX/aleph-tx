//! Core execution domain identifiers, fixed-point price/size/bps newtypes,
//! deterministic clock abstraction, and lock-free zero-allocation 6-stage latency histograms.

pub mod clock;
pub mod ids;
pub mod latency_hist;
pub mod newtypes;
pub mod policy;

pub use clock::{Clock, SystemClock, VirtualClock};
pub use ids::{
    ArcusClientOrderId, HyperliquidCloid, InstrumentId, JournalNs, LatencyStage, LatencyTrace,
    LighterClientOrderIndex, MonotonicNs, ReceiptNs, SourceNs, VenueId, VenueMarketId,
};
pub use latency_hist::{
    HdrHistogram, HistogramSummary, LatencyHistogram6, PipelineLatencyStage, StageHistogram,
};
pub use newtypes::{Bps, PriceTicks, SizeLots};
pub use policy::{CancelLeasePolicy, RejectEffect};
