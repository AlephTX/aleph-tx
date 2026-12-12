//! Shared venue-agnostic preflight primitives across live strategy runners.

use anyhow::{Result, ensure};
use rust_decimal::Decimal;

/// Lighter reports Standard as account_type 0. A missing field cannot prove a fee tier.
pub(crate) fn ensure_lighter_standard_account(account_type: Option<i64>) -> Result<()> {
    ensure!(
        account_type == Some(0),
        "Lighter Core Standard account_type 0 required, reported {account_type:?}"
    );
    Ok(())
}

/// Require Lighter Core Standard (`account_type == 0`) whenever either Lighter fee leg assumes
/// zero/non-positive (or non-finite) fees.
pub(crate) fn ensure_lighter_fee_tier_account(
    entry_fee_bps: f64,
    exit_fee_bps: f64,
    account_type: Option<i64>,
) -> Result<()> {
    if !entry_fee_bps.is_finite()
        || !exit_fee_bps.is_finite()
        || entry_fee_bps <= 0.0
        || exit_fee_bps <= 0.0
    {
        ensure_lighter_standard_account(account_type)?;
    }
    Ok(())
}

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

/// Enforce USD quote currency for live Arcus Equity perpetual markets.
pub(crate) fn ensure_arcus_usd_quote(market: &crate::exchanges::arcus::Market) -> Result<()> {
    ensure!(
        market.quote_asset.eq_ignore_ascii_case("USD"),
        "Arcus market {} requires USD quote currency, got '{}'",
        market.market_display_name,
        market.quote_asset
    );
    Ok(())
}

/// Validate live Arcus venue market metadata and configured order size / notional minimums.
pub(crate) fn validate_arcus_market_preflight(
    market: &crate::exchanges::arcus::Market,
    clip_usd: f64,
    configured_min_order_size: Option<f64>,
    configured_min_notional_usd: Option<f64>,
) -> Result<()> {
    ensure!(
        market.status == "ONLINE" && market.contract_type == "PERPETUAL",
        "Arcus market {} is not an ONLINE PERPETUAL (status={}, type={})",
        market.market_display_name,
        market.status,
        market.contract_type
    );
    ensure!(
        market.tick_size > Decimal::ZERO
            && market.step_size > Decimal::ZERO
            && market.min_order_size > Decimal::ZERO
            && market.min_order_notional >= Decimal::ZERO,
        "Arcus market {} has invalid constraints (tick={}, step={}, min_sz={}, min_ntl={})",
        market.market_display_name,
        market.tick_size,
        market.step_size,
        market.min_order_size,
        market.min_order_notional
    );
    let clip = clip_usd
        .is_finite()
        .then(|| Decimal::from_f64_retain(clip_usd))
        .flatten()
        .ok_or_else(|| anyhow::anyhow!("non-finite clip_usd ({clip_usd})"))?;
    ensure!(
        clip >= market.min_order_notional,
        "configured clip_usd ({clip}) below Arcus {} min_order_notional ({})",
        market.market_display_name,
        market.min_order_notional
    );
    if let Some(cfg_min_sz) = configured_min_order_size {
        let min_sz = cfg_min_sz
            .is_finite()
            .then(|| Decimal::from_f64_retain(cfg_min_sz))
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("non-finite min_order_size ({cfg_min_sz})"))?;
        ensure!(
            min_sz + Decimal::new(1, 9) >= market.min_order_size,
            "configured min_order_size ({min_sz}) below Arcus {} min_order_size ({})",
            market.market_display_name,
            market.min_order_size
        );
    }
    if let Some(cfg_min_ntl) = configured_min_notional_usd {
        let min_ntl = cfg_min_ntl
            .is_finite()
            .then(|| Decimal::from_f64_retain(cfg_min_ntl))
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("non-finite min_notional_usd ({cfg_min_ntl})"))?;
        ensure!(
            min_ntl + Decimal::new(1, 6) >= market.min_order_notional,
            "configured min_notional_usd ({min_ntl}) below Arcus {} min_order_notional ({})",
            market.market_display_name,
            market.min_order_notional
        );
    }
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

    #[test]
    fn arcus_market_preflight_enforces_status_and_order_minimums() {
        let mut mkt: crate::exchanges::arcus::Market = serde_json::from_value(serde_json::json!({
            "marketId": 88,
            "marketDisplayName": "NVDA-USD",
            "status": "ONLINE",
            "type": "PERPETUAL",
            "baseAsset": "NVDA",
            "quoteAsset": "USD",
            "tickSize": "0.01",
            "stepSize": "0.01",
            "minOrderSize": "0.05",
            "maxOrderSize": "1000",
            "minOrderNotional": "10",
            "tickTiers": []
        }))
        .unwrap();
        assert!(validate_arcus_market_preflight(&mkt, 20.0, Some(0.05), Some(10.0)).is_ok());
        assert!(ensure_arcus_usd_quote(&mkt).is_ok());
        assert!(validate_arcus_market_preflight(&mkt, 9.5, Some(0.05), Some(10.0)).is_err());
        assert!(validate_arcus_market_preflight(&mkt, 20.0, Some(0.01), Some(10.0)).is_err());
        assert!(validate_arcus_market_preflight(&mkt, 20.0, Some(0.05), Some(5.0)).is_err());
        mkt.quote_asset = "usd".to_owned();
        assert!(ensure_arcus_usd_quote(&mkt).is_ok());
        for bad_quote in ["USDT", "BTC", ""] {
            mkt.quote_asset = bad_quote.to_owned();
            assert!(ensure_arcus_usd_quote(&mkt).is_err());
        }
        mkt.status = "HALTED".to_owned();
        assert!(validate_arcus_market_preflight(&mkt, 20.0, None, None).is_err());
    }
}
