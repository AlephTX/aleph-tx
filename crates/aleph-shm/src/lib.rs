//! Lock-free shared-memory readers for AlephTX (`ShmReader`, `ShmDepthReader`,
//! `ShmEventReader`, `ShmEventReaderV2`).
//!
//! Intentionally free of `tokio` and `reqwest` so Loom model checking (`RUSTFLAGS="--cfg loom"`)
//! compiles and executes directly against `aleph-shm`.

pub mod backing;
pub mod bbo;
pub mod depth;
pub mod error;
pub mod event;
pub mod path;
mod seqlock;

pub use aleph_abi::{
    DEPTH_LEVELS, DEPTH_MAGIC_V12, EventType, FEEDER_RECEIPT_NS_OFFSET, FeeSource, NUM_EXCHANGES,
    NUM_SYMBOLS, PriceLevel, SHM_MAGIC_V12, ShmBboMessage, ShmDepthSnapshot, ShmPrivateEvent,
    ShmPrivateEventV2,
};
pub use backing::Align64;
pub use bbo::ShmReader;
pub use depth::ShmDepthReader;
pub use error::{ShmError, ShmResult};
pub use event::{ShmEventReader, ShmEventReaderV2};
pub use path::{DEFAULT_SHM_DIR, SHM_DIR_ENV, shm_dir, shm_path};

#[cfg(all(test, not(loom), not(miri)))]
mod bench_latency;
