use super::super::hl::HyperliquidLivePort;
use super::super::verification::tests::mock_exchange;
use super::*;
use crate::exchanges::hyperliquid::{HyperliquidInfo, Network as HlNetwork};
use crate::runtime::venue_port::{VenueMarketSpec, VenuePort};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn arcus_meta_parser_handles_wire_fields_duplicates_and_fail_closed_oracle() {
    let now_ms = 1_800_000_000_000_u64;
    let markets: Vec<ArcusMarket> = serde_json::from_value(json!([
        {
            "marketId": 1, "marketDisplayName": "NVDA-USD", "status": "ONLINE",
            "type": "PERPETUAL", "baseAsset": "NVDA", "quoteAsset": "USDG",
            "tickSize": "0.01", "stepSize": "0.01", "minOrderSize": "0.01",
            "maxOrderSize": "100", "minOrderNotional": "5",
            "oraclePrice": "150.10", "markPrice": "150.25",
            "fundingRate": "0.00015", "nextFundingRate": "0.00018",
            "nextFundingAt": 1800003600000000_i64
        },
        {
            "marketId": 2, "marketDisplayName": "IDX-USD", "status": "ONLINE",
            "type": "PERPETUAL", "baseAsset": "IDX", "quoteAsset": "USDG",
            "tickSize": "0.01", "stepSize": "0.01", "minOrderSize": "0.01",
            "maxOrderSize": "100", "minOrderNotional": "5",
            "indexPrice": "42.50", "markPrice": "43.00",
            "fundingRate": "-0.00010"
        },
        {
            "marketId": 3, "marketDisplayName": "MARK-ONLY-USD", "status": "ONLINE",
            "type": "PERPETUAL", "baseAsset": "MK", "quoteAsset": "USDG",
            "tickSize": "0.01", "stepSize": "0.01", "minOrderSize": "0.01",
            "maxOrderSize": "100", "minOrderNotional": "5",
            "markPrice": "99.99"
        },
        {
            "marketId": 4, "marketDisplayName": "BAD-ORACLE-USD", "status": "ONLINE",
            "type": "PERPETUAL", "baseAsset": "BO", "quoteAsset": "USDG",
            "tickSize": "0.01", "stepSize": "0.01", "minOrderSize": "0.01",
            "maxOrderSize": "100", "minOrderNotional": "5",
            "oraclePrice": "0", "indexPrice": "88.00"
        },
        {
            "marketId": 5, "marketDisplayName": "DUP-USD", "status": "ONLINE",
            "type": "PERPETUAL", "baseAsset": "DUP", "quoteAsset": "USDG",
            "tickSize": "0.01", "stepSize": "0.01", "minOrderSize": "0.01",
            "maxOrderSize": "100", "minOrderNotional": "5",
            "oraclePrice": "10.00"
        },
        {
            "marketId": 6, "marketDisplayName": "DUP-USD", "status": "ONLINE",
            "type": "PERPETUAL", "baseAsset": "DUP", "quoteAsset": "USDG",
            "tickSize": "0.01", "stepSize": "0.01", "minOrderSize": "0.01",
            "maxOrderSize": "100", "minOrderNotional": "5",
            "oraclePrice": "10.01"
        }
    ]))
    .unwrap();

    let map = build_arcus_meta_map(&markets, now_ms);
    let nvda = map.get("NVDA-USD").expect("NVDA-USD present");
    assert_eq!(nvda.oracle_px, Some(Decimal::new(15010, 2)));
    let f = nvda.funding.expect("NVDA funding");
    assert!((f.rate_bps_per_period - 1.8).abs() < 1e-9);
    assert_eq!(f.period_ms, HOUR_MS);
    assert_eq!(f.next_settlement_ms, 1_800_003_600_000);

    // indexPrice used when oraclePrice is omitted; fundingRate fallback + top-of-hour next settle.
    let idx = map.get("IDX-USD").expect("IDX-USD present");
    assert_eq!(idx.oracle_px, Some(Decimal::new(4250, 2)));
    assert!((idx.funding.unwrap().rate_bps_per_period + 1.0).abs() < 1e-9);

    // markPrice MUST NEVER substitute as an independent oracle.
    assert_eq!(map.get("MARK-ONLY-USD").unwrap().oracle_px, None);
    // Explicitly invalid oraclePrice="0" MUST fail closed instead of falling back to indexPrice.
    assert_eq!(map.get("BAD-ORACLE-USD").unwrap().oracle_px, None);
    // Duplicate marketDisplayName MUST be omitted fail-closed.
    assert!(!map.contains_key("DUP-USD"));
}

#[test]
fn meta_store_enforces_monotonic_anti_rollback_race_clamp_and_nonblocking_try_lock() {
    let handle = VenueMetaHandle::empty("NVDA-USD", "arcus");
    let store = handle.store();
    let t1 = 1_800_000_010_000_u64;
    let t2 = t1 + 15_000;

    let mut fresh_map = BTreeMap::new();
    fresh_map.insert(
        "NVDA-USD".to_owned(),
        CachedLegMeta {
            funding: Some(VenueLegFundingSample {
                rate_bps_per_period: 1.5,
                period_ms: HOUR_MS,
                next_settlement_ms: t2 + 1_000_000,
                sampled_at_ms: t2,
            }),
            oracle_px: Some(Decimal::new(15000, 2)),
            oracle_source_ms: t2,
            oracle_receipt_ms: t2,
        },
    );
    assert!(store.replace_if_newer(fresh_map, t2));

    // Older cached startup snapshot at t1 MUST NOT overwrite newer t2 snapshot!
    let mut stale_map = BTreeMap::new();
    stale_map.insert(
        "NVDA-USD".to_owned(),
        CachedLegMeta {
            funding: None,
            oracle_px: Some(Decimal::new(14000, 2)),
            oracle_source_ms: t1,
            oracle_receipt_ms: t1,
        },
    );
    assert!(!store.replace_if_newer(stale_map, t1));
    assert_eq!(
        handle.try_read_oracle(t2).unwrap().price,
        Decimal::new(15000, 2)
    );

    // Small background-thread race (receipt 500ms ahead of tick now_ms) clamps cleanly to now_ms.
    let race_now = t2 - 500;
    let clamped_o = handle.try_read_oracle(race_now).unwrap();
    assert_eq!(clamped_o.receipt_ms, race_now);
    assert_eq!(clamped_o.source_ms, race_now);
    assert_eq!(
        handle.try_read_funding(race_now).unwrap().sampled_at_ms,
        race_now
    );

    // Genuine future clock skew (> 1_000ms) fails closed to None.
    assert!(handle.try_read_oracle(t2 - 1_500).is_none());
    assert!(handle.try_read_funding(t2 - 1_500).is_none());

    // Past next_settlement_ms fails closed to None.
    assert!(handle.try_read_funding(t2 + 1_000_001).is_none());

    // Contended lock NEVER blocks: returns None immediately.
    let _hold = store.inner.lock().unwrap();
    assert!(handle.try_read_oracle(t2).is_none());
    assert!(handle.try_read_funding(t2).is_none());
}

#[tokio::test]
async fn hl_connect_seeds_nonblocking_funding_and_oracle_with_zero_hotpath_io() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_srv = Arc::clone(&calls);
    let url = mock_exchange(move |_path, body| {
        calls_srv.fetch_add(1, Ordering::SeqCst);
        match body["type"].as_str() {
            Some("userAbstraction") => json!("disabled"),
            Some("perpDexs") => json!([null, {"name": "xyz"}]),
            Some("metaAndAssetCtxs") => json!([
                {"universe": [{"name": "xyz:NVDA", "szDecimals": 2, "maxLeverage": 10, "growthMode": "enabled"}]},
                [{"funding": "0.00025", "markPx": "151.10", "oraclePx": "151.05", "openInterest": "1000"}]
            ]),
            _ => json!({}),
        }
    })
    .await;

    let info = HyperliquidInfo::new(HlNetwork::Testnet)
        .unwrap()
        .with_test_url(url);
    let spec: VenueMarketSpec = serde_json::from_value(json!({
        "venue": "trade_xyz",
        "market": "xyz:NVDA",
        "maker_fee_bps": 0.3,
        "taker_fee_bps": 0.9
    }))
    .unwrap();
    let mut env = BTreeMap::new();
    env.insert(
        "HYPERLIQUID_ACCOUNT_ADDRESS".to_owned(),
        format!("0x{}", "11".repeat(20)),
    );
    let port = HyperliquidLivePort::connect_with_info(spec, &env, None, 250, false, info)
        .await
        .unwrap();
    let calls_after_connect = calls.load(Ordering::SeqCst);
    let now_ms = SystemClock.now_unix_ms();

    let f = port
        .try_read_funding_sample(now_ms)
        .expect("seeded HL funding");
    assert!((f.rate_bps_per_period - 2.5).abs() < 1e-9);
    assert_eq!(f.period_ms, HOUR_MS);
    assert!(f.next_settlement_ms >= now_ms);

    let o = port
        .try_read_oracle_sample(now_ms)
        .expect("seeded HL oracle");
    assert_eq!(o.source_id, "hyperliquid:xyz");
    assert_eq!(o.price, Decimal::new(15105, 2));
    assert!(o.receipt_ms <= now_ms);

    // Strictly ZERO network I/O during synchronous try_read_*!
    assert_eq!(calls.load(Ordering::SeqCst), calls_after_connect);
}

#[tokio::test]
async fn lighter_funding_rates_parser_converts_8h_to_hourly_filters_venue_and_drops_dupes() {
    let url = mock_exchange(|path, _| match path {
        "/api/v1/funding-rates" => json!({
            "code": 200,
            "funding_rates": [
                {"exchange": "binance", "market_id": 11, "rate": "0.0080"},
                {"exchange": "lighter", "market_id": 11, "rate": "0.0008"},
                {"exchange": "lighter", "market_id": 13, "rate": -0.0016},
                {"exchange": "lighter", "market_id": 14, "rate": "0.0008"},
                {"exchange": "lighter", "market_id": 14, "rate": "0.0009"}
            ]
        }),
        _ => json!({"code": 404}),
    })
    .await;

    let http = reqwest::Client::new();
    let now_ms = 1_800_000_000_000_u64;
    let map = fetch_lighter_funding_map(&http, &url, now_ms)
        .await
        .unwrap();
    // 0.0008 / 8 * 10_000 = +1.0 bps/h
    let m11 = map.get("11").expect("market 11");
    assert!((m11.funding.unwrap().rate_bps_per_period - 1.0).abs() < 1e-9);
    assert_eq!(m11.oracle_px, None);
    // -0.0016 / 8 * 10_000 = -2.0 bps/h
    let m13 = map.get("13").expect("market 13");
    assert!((m13.funding.unwrap().rate_bps_per_period + 2.0).abs() < 1e-9);
    // Duplicate market_id 14 omitted fail-closed.
    assert!(!map.contains_key("14"));
}
