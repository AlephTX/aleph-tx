//! Pinned Linux x86-64 Lighter Go CGO signer FFI crate.
//!
//! Only crates that depend on `aleph-lighter-ffi` (controlled in `aleph-tx` by
//! the `venue-lighter` Cargo feature) link `src/native/lighter-signer-linux-amd64.so`
//! and its bundled Go runtime.

use zeroize::Zeroizing;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod native;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use native::*;

/// Safe wrapper for a signed Lighter transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedTransaction {
    pub tx_type: u8,
    pub tx_info: String,
    pub tx_hash: String,
}

/// Validates a Lighter market index (`0..2^48`, excluding the v1.0.12 reserved null market 255).
#[must_use]
pub fn valid_market_id(id: i64) -> bool {
    (0..(1 << 48)).contains(&id) && id != 255
}

/// Validates and copies a secret string into a pre-sized zeroized NUL-terminated buffer.
/// Rejects embedded NUL bytes on the borrowed slice first so `CString::new` never
/// leaves an unzeroized `Vec<u8>` inside a dropped `NulError` or grows on push.
pub fn nul_terminated_secret_bytes(secret: &str) -> Result<Zeroizing<Vec<u8>>, &'static str> {
    if secret.as_bytes().contains(&0) {
        return Err("Invalid Lighter private key encoding");
    }
    let cap = secret
        .len()
        .checked_add(1)
        .ok_or("Invalid Lighter private key encoding")?;
    let mut buf = Zeroizing::new(Vec::with_capacity(cap));
    buf.extend_from_slice(secret.as_bytes());
    buf.push(0);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::{nul_terminated_secret_bytes, valid_market_id};

    #[test]
    fn nul_terminated_secret_bytes_rejects_embedded_nul_and_avoids_reallocation() {
        assert!(nul_terminated_secret_bytes("abc\0def").is_err());
        let ok = nul_terminated_secret_bytes("deadbeef").unwrap();
        assert_eq!(ok.as_slice(), b"deadbeef\0");
        assert_eq!(ok.capacity(), "deadbeef".len() + 1);
    }

    #[test]
    fn valid_market_id_rejects_negative_reserved_and_out_of_range() {
        assert!(!valid_market_id(-1));
        assert!(valid_market_id(0));
        assert!(valid_market_id(254));
        assert!(!valid_market_id(255));
        assert!(valid_market_id(256));
        assert!(valid_market_id((1 << 48) - 1));
        assert!(!valid_market_id(1 << 48));
    }
}
