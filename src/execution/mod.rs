//! Layer 3 venue-agnostic shared execution core (re-exported from [`aleph_exec`]).

pub use aleph_exec::dms;
pub use aleph_exec::gateway;
#[cfg(test)]
mod invariants;
pub use aleph_exec::journal;
pub use aleph_exec::oms;
pub use aleph_exec::risk_pipeline;
pub use aleph_exec::typestate;
pub mod types {
    pub use aleph_domain::*;
}

pub use aleph_exec::*;

impl From<crate::exchanges::arcus::Side> for OmsSide {
    fn from(side: crate::exchanges::arcus::Side) -> Self {
        match side {
            crate::exchanges::arcus::Side::Buy => Self::Buy,
            crate::exchanges::arcus::Side::Sell => Self::Sell,
        }
    }
}

impl From<crate::exchanges::arcus::TimeInForce> for OmsTimeInForce {
    fn from(tif: crate::exchanges::arcus::TimeInForce) -> Self {
        match tif {
            crate::exchanges::arcus::TimeInForce::Gtt => Self::Gtt,
            crate::exchanges::arcus::TimeInForce::Fok => Self::Fok,
            crate::exchanges::arcus::TimeInForce::Ioc => Self::Ioc,
            crate::exchanges::arcus::TimeInForce::Alo => Self::Alo,
        }
    }
}
