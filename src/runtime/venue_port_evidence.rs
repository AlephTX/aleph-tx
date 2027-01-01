//! Typed venue observations used by reconciliation and shutdown.
use super::VenueOrderResult;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Single invocation only. This must never be serialized as a recovery request.
pub struct FencedIoc {
    pub(crate) wire: super::VenueOrderReq,
    pub(crate) market: u32,
    pub(crate) oid: Option<String>,
    pub(crate) submission: std::ops::RangeInclusive<std::time::Instant>,
    pub(crate) reported_fill: Decimal,
    pub(crate) reported_average: Option<Decimal>,
}

/// A local observation is deliberately unusable as a venue receipt. These
/// labels convey neither sequence completeness nor permission to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FencedObservation {
    Filled,
    Partial,
    CanceledZero,
}

impl FencedObservation {
    pub(crate) fn label(observed: Option<Self>) -> &'static str {
        match observed {
            Some(Self::Filled) => "filled",
            Some(Self::Partial) => "partial",
            Some(Self::CanceledZero) => "canceled_zero",
            None => "unproven",
        }
    }
}

/// Authoritative account state snapshot returned by a [`super::VenuePort`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct VenueAccountState {
    pub equity_usd: f64,
    pub available_margin_usd: f64,
    pub position_qty: Decimal,
    pub open_orders_count: usize,
    pub observed_at_ms: u64,
    pub is_authoritative: bool,
}

/// The two exact final-sweep fences. A cache projection is a diagnostic only.
/// The caller supplies local time bounds from that same stop.
#[derive(Clone, Copy, Debug)]
pub struct ShutdownObservationWindow {
    pub(crate) list_fence: std::time::Instant,
    pub(crate) account_fence: std::time::Instant,
    pub(crate) list_start_ms: u64,
    pub(crate) account_start_ms: u64,
    pub(crate) end_ms: u64,
}

/// Absence of a terminal is usually inconclusive. Only explicit, typed
/// negative answers can enter the operator-attestation path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryLookup {
    Terminal(VenueOrderResult),
    NotFound,
    Unsupported,
    Inconclusive,
}

/// A pre-dispatch observation only. Never evidence about an in-flight order.
/// No account identity leaves the adapter.
#[derive(Clone, Copy, Debug)]
pub struct ShutdownOrderPool {
    pub used: u64,
    pub cap: u64,
    /// Relative delay from the pool response. Only explicit zero confirms no delay.
    pub next_available_ms: Option<u64>,
}
