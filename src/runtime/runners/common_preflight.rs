//! Shared venue-agnostic preflight primitives across live strategy runners.

use anyhow::{Result, ensure};
use rust_decimal::Decimal;

/// Compute `(min, p50, p95)` latency in milliseconds for non-empty finite sample slices.
#[must_use]
pub fn latency_stats_ms(mut samples: Vec<f64>) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let min = samples[0];
    let p50 = samples[n / 2];
    let p95 = samples[((n as f64) * 0.95).ceil().min(n as f64) as usize - 1];
    (min, p50, p95)
}

/// Fail-closed isolation check ensuring an L1 EVM address is never shared across forbidden tracks.
pub fn validate_l1_address_isolation(own_l1_address: &str, forbidden: &[String]) -> Result<()> {
    if forbidden.is_empty() {
        return Ok(());
    }
    let own = own_l1_address.trim();
    ensure!(
        !own.is_empty(),
        "L1 address isolation failed: own L1 address is empty while forbidden_shared_l1_addresses is non-empty"
    );
    for entry in forbidden {
        let banned = entry.trim();
        ensure!(
            !banned.is_empty(),
            "L1 address isolation failed: forbidden_shared_l1_addresses contains an empty entry"
        );
        ensure!(
            !own.eq_ignore_ascii_case(banned),
            "HOLD: L1 address {own} matches forbidden shared L1 address {banned}"
        );
    }
    Ok(())
}

/// Verify clean flat startup on a single venue/symbol (zero open orders and zero residual position).
pub fn ensure_venue_flat_start(
    venue: &str,
    symbol: &str,
    open_orders: usize,
    position_qty: Decimal,
    dust_tolerance: Decimal,
) -> Result<()> {
    ensure!(
        open_orders == 0,
        "refusing startup with {open_orders} open order(s) on {venue} {symbol}"
    );
    let tol = dust_tolerance.abs();
    ensure!(
        position_qty.abs() <= tol,
        "refusing startup with non-zero {venue} {symbol} position ({position_qty})"
    );
    Ok(())
}

/// Verify `remote_ms > 0` and clock skew `|local_ms - remote_ms| <= max_skew_ms`, returning skew ms.
pub fn ensure_clock_skew_within_ms(
    venue: &str,
    local_ms: u64,
    remote_ms: u64,
    max_skew_ms: u64,
) -> Result<u64> {
    ensure!(
        remote_ms > 0,
        "{venue} reported non-positive remote timestamp {remote_ms}"
    );
    let skew_ms = local_ms.abs_diff(remote_ms);
    ensure!(
        skew_ms <= max_skew_ms,
        "{venue} clock skew {skew_ms}ms exceeds limit {max_skew_ms}ms (local={local_ms}, remote={remote_ms})"
    );
    Ok(skew_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_stats_computes_min_p50_p95() {
        assert_eq!(latency_stats_ms(vec![]), (0.0, 0.0, 0.0));
        let (min, p50, p95) = latency_stats_ms(vec![50.0, 10.0, 20.0, 40.0, 30.0]);
        assert_eq!(min, 10.0);
        assert_eq!(p50, 30.0);
        assert_eq!(p95, 50.0);
    }

    #[test]
    fn l1_isolation_blocks_matching_address_case_insensitively() {
        assert!(validate_l1_address_isolation("0xabc", &[]).is_ok());
        assert!(validate_l1_address_isolation("0xabc", &["0xdef".into()]).is_ok());
        assert!(validate_l1_address_isolation("0xabc", &["0xABC".into()]).is_err());
        assert!(validate_l1_address_isolation("", &["0xdef".into()]).is_err());
    }

    #[test]
    fn flat_start_and_clock_skew_enforce_exact_bounds() {
        assert!(
            ensure_venue_flat_start("Arcus", "NVDA-USD", 0, Decimal::ZERO, Decimal::ZERO).is_ok()
        );
        assert!(
            ensure_venue_flat_start("Arcus", "NVDA-USD", 1, Decimal::ZERO, Decimal::ZERO).is_err()
        );
        assert!(
            ensure_venue_flat_start(
                "Lighter-RH",
                "NVDA",
                0,
                Decimal::new(5, 10),
                Decimal::new(1, 9)
            )
            .is_ok()
        );
        assert!(
            ensure_venue_flat_start(
                "Lighter-RH",
                "NVDA",
                0,
                Decimal::new(2, 9),
                Decimal::new(1, 9)
            )
            .is_err()
        );

        assert_eq!(
            ensure_clock_skew_within_ms("HL", 10_000, 10_250, 500).unwrap(),
            250
        );
        assert!(ensure_clock_skew_within_ms("HL", 10_000, 0, 500).is_err());
        assert!(ensure_clock_skew_within_ms("HL", 10_000, 10_600, 500).is_err());
    }
}
