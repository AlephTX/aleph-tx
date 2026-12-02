//! Compatibility re-exports for order book depth shared-memory reader from [`aleph_shm`].

pub use aleph_shm::{
    Align64, DEPTH_LEVELS, DEPTH_MAGIC_V12, PriceLevel, ShmDepthReader, ShmDepthSnapshot,
};
