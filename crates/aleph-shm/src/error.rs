//! Error types for shared-memory mapping, layout validation, and ABI verification.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ShmError {
    #[error("shared memory I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("shared memory layout error: {0}")]
    InvalidLayout(String),

    #[error("shared memory ABI magic mismatch: {0}")]
    MagicMismatch(String),
}

pub type ShmResult<T> = std::result::Result<T, ShmError>;
