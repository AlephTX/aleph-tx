//! C-ABI shared-memory wire schemas and compile-time layout assertions for AlephTX.
//!
//! Zero external dependencies; every struct and constant is verified against the Go
//! feeder layout at compile time.

pub mod bbo;
pub mod depth;
pub mod events;

pub use bbo::{FEEDER_RECEIPT_NS_OFFSET, NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12, ShmBboMessage};
pub use depth::{DEPTH_LEVELS, DEPTH_MAGIC_V12, PriceLevel, ShmDepthSnapshot};
pub use events::{
    EventType, FeeSource, OrderCanceledV2Params, OrderCreatedV2Params, OrderFilledV1Params,
    OrderFilledV2Params, ShmPrivateEvent, ShmPrivateEventV2,
};
