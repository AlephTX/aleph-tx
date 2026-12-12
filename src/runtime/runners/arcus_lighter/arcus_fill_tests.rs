use super::{ArcusAccountEvidence, ArcusLegIntent, ArcusSide, ArcusSubmitOutcome};
use crate::exchanges::arcus::{Fill, Order};
use crate::strategy::sequential_basis::EntropyLighterConfig;
use crate::telemetry_sink::basis::BasisTelemetry;
use rust_decimal::Decimal;
use serde_json::{Value, json};

fn fill(trade: &str, order: &str, client: Option<&str>, size: &str, fee: &str) -> Fill {
    serde_json::from_value(json!({
        "tradeId":trade,"orderId":order,"clientId":client,"marketId":12,"side":"BUY",
        "size":size,"price":"50.25","fee":fee,"role":"maker","createdAt":1700000000123456_u64
    }))
    .unwrap()
}

#[tokio::test]
async fn reconciled_primary_trades_reach_the_session_file_once_per_fill() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let cfg = EntropyLighterConfig {
        hl_dex: "arcus".into(),
        hl_coin: "TEST-USD".into(),
        lighter_market_id: 37,
        ..Default::default()
    };
    let sink = BasisTelemetry::open(&dir, &cfg, 12, Some(7), 8, 1000.0).unwrap();
    let intent = ArcusLegIntent {
        market_id: 12,
        client_id: "local".into(),
        side: ArcusSide::Buy,
        qty: Decimal::ONE,
        limit_price: Decimal::from(51),
        sent_at_us: 1700000000000000,
        prev_inv_arc: Decimal::ZERO,
    };
    // No receipt survived. The terminal order from scoped history links local client ID to venue ID.
    let history: Vec<Order> = serde_json::from_value(json!([{
        "orderId":"venue-1","clientId":"local","marketId":12,"side":"BUY","status":"FILLED","price":"51",
        "originalSize":"1","remainingSize":"0","updatedAt":1700000000321000_u64
    }])).unwrap();
    let submit = ArcusSubmitOutcome::Ambiguous {
        reason: "response lost".into(),
    };
    let mut fills = vec![
        fill("a", "venue-1", None, "0.4", "-0.01"),
        fill("b", "venue-1", Some("local"), "0.6", "0.02"),
        fill("a", "venue-1", None, "0.4", "-0.01"),
        fill("foreign", "sibling", Some("other"), "1", "9.99"),
    ];
    let verify = |sink: &BasisTelemetry, rows: &[Fill], position, quote_asset| {
        ArcusAccountEvidence {
            direct: None,
            open: &[],
            history: &history,
            fills: rows,
            position,
        }
        .verify_terminal(&intent, &submit, None, quote_asset, Some(sink))
    };
    assert!(
        verify(&sink, &fills, Decimal::ZERO, "USD")
            .unwrap()
            .is_none()
    );
    // Conflicting duplicates cannot prove a terminal fill or produce telemetry.
    fills[2].fee = Decimal::from(20);
    assert!(verify(&sink, &fills, Decimal::ONE, "USD").is_err());
    fills[2].fee = Decimal::new(-1, 2);
    assert_eq!(
        verify(&sink, &fills, Decimal::ONE, "USD")
            .unwrap()
            .unwrap()
            .filled_qty,
        Decimal::ONE
    );
    sink.stopped().await;

    let path = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let sid = path.file_stem().unwrap().to_str().unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    // Captured output supplies this synthetic session to ingestion parity checks.
    print!("{raw}");
    let rows: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let kinds: Vec<_> = rows.iter().map(|r| r["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["session", "basis_fill", "basis_fill", "stopped"]);
    assert_eq!(rows[0]["primary_market_id"], "12");
    assert_eq!(rows[0]["hedge_market_id"], "37");
    assert_eq!(rows[0]["primary_account_id"], "7");
    for r in &rows[1..3] {
        assert_eq!(r["session_id"], sid);
        assert_eq!(r["leg"], "primary");
        assert_eq!(r["venue"], "arcus");
        assert_eq!(r["market_id"], "12");
        assert_eq!(r["account_id"], "7");
        assert_eq!(r["side"], "buy");
        assert_eq!(r["order_id"], "venue-1");
        assert_eq!(r["evidence_source"], "arcus_order_fills");
        assert_eq!(r["price"], "50.25");
        assert_eq!(r["exchange_ts_ms"], 1700000000123_u64);
    }
    assert_eq!(rows[1]["trade_id"], "a");
    assert_eq!(rows[1]["size"], "0.4");
    assert_eq!(rows[1]["fee_usd"], "-0.01");
    assert_eq!(rows[1]["fee_source"], "reported");
    assert_eq!(rows[2]["trade_id"], "b");
    assert_eq!(rows[2]["size"], "0.6");
    assert_eq!(rows[2]["fee_asset"], "USD");
    // A quoted stablecoin fee is preserved in its original unit.
    let stable_dir = dir.join("stablecoin");
    let stable_sink = BasisTelemetry::open(&stable_dir, &cfg, 12, Some(7), 8, 1000.0).unwrap();
    let stable = [fill("third", "venue-1", Some("local"), "1", "0.05")];
    assert_eq!(
        verify(&stable_sink, &stable, Decimal::ONE, "USDC")
            .unwrap()
            .unwrap()
            .filled_qty,
        Decimal::ONE
    );

    stable_sink.stopped().await;
    let stable_file = std::fs::read_dir(stable_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let stable_raw = std::fs::read_to_string(stable_file).unwrap();
    let stable_row: Value = serde_json::from_str(stable_raw.lines().nth(1).unwrap()).unwrap();
    assert_eq!(stable_row["quote_asset"], "USDC");
    assert_eq!(stable_row["fee_asset"], "USDC");
    assert_eq!(stable_row["fee_amount"], "0.05");
    assert_eq!(stable_row["fee_source"], "unknown");
    assert!(stable_row["fee_usd"].is_null());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn verified_lighter_hedge_fills_dedup_and_derive_ppm_fee_estimates() {
    use crate::exchanges::lighter::private_ws::LighterWsFill;

    let lt_fill =
        |id: i64, size: &str, price: &str, taker_fee: Option<i64>, coi: i64| -> LighterWsFill {
            serde_json::from_value(json!({
                "trade_id": id,
                "market_id": 37,
                "size": size,
                "price": price,
                "ask_id": 100,
                "bid_id": 200 + id,
                "ask_account_id": 8,
                "bid_account_id": 99,
                "ask_client_id": coi,
                "bid_client_id": 555,
                "is_maker_ask": false,
                "timestamp": 1700000100,
                "taker_fee": taker_fee,
                "transaction_time": 1700000100456_u64
            }))
            .unwrap()
        };

    for (dex, expected_exchange) in [
        ("arcus", "arcus_lighter_basis"),
        ("io", "entropy_lighter_basis"),
        ("xyz", "trade_xyz_lighter_basis"),
    ] {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let cfg = EntropyLighterConfig {
            hl_dex: dex.into(),
            hl_coin: "TEST-USD".into(),
            lighter_market_id: 37,
            ..Default::default()
        };
        let sink = BasisTelemetry::open(&dir, &cfg, 12, None, 8, 1000.0).unwrap();

        // Conflicting duplicate trade_id suppresses export.
        let bad = vec![
            lt_fill(10, "0.4", "50", Some(200), 901),
            lt_fill(10, "0.4", "51", Some(200), 901),
            lt_fill(11, "0.6", "50", None, 901),
        ];
        sink.verified_lighter_fills("h-901", 901, false, Decimal::ONE, "USD", &bad);

        // Foreign market/order and exact duplicate trade_id are handled cleanly.
        let mut self_trade = lt_fill(98, "1", "50", Some(200), 901);
        self_trade.bid_account_id = Some(8);
        let fills = vec![
            lt_fill(10, "0.4", "50", Some(200), 901),
            lt_fill(10, "0.4", "50", Some(200), 901),
            lt_fill(11, "0.6", "50", None, 901),
            lt_fill(12, "5.0", "50", Some(200), 999),
            self_trade,
        ];
        sink.verified_lighter_fills("h-902", 901, false, Decimal::ONE, "USD", &fills);
        sink.stopped().await;

        let path = std::fs::read_dir(&dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let raw = std::fs::read_to_string(&path).unwrap();
        let rows: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let kinds: Vec<_> = rows.iter().map(|r| r["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["session", "basis_fill", "basis_fill", "stopped"]);
        assert_eq!(rows[0]["exchange"], expected_exchange);
        assert_eq!(rows[1]["leg"], "hedge");
        assert_eq!(rows[1]["venue"], "lighter");
        assert_eq!(rows[1]["evidence_source"], "lighter_ws_fills");
        assert_eq!(rows[1]["account_id"], "8");
        assert_eq!(rows[1]["market_id"], "37");
        assert_eq!(rows[1]["order_id"], "100");
        assert_eq!(rows[1]["order_id_source"], "venue_order_index");
        assert_eq!(rows[1]["trade_id"], "10");
        assert_eq!(rows[1]["side"], "sell");
        assert_eq!(rows[1]["fee_amount"], "0.004");
        assert_eq!(rows[1]["fee_asset"], "USD");
        assert_eq!(rows[1]["fee_source"], "rate_derived");
        assert!(rows[1]["fee_usd"].is_null());
        assert_eq!(rows[2]["trade_id"], "11");
        assert!(rows[2]["fee_amount"].is_null());
        assert_eq!(rows[2]["fee_source"], "missing");
        assert!(rows[2]["fee_usd"].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn verified_hl_primary_fills_dedup_and_preserve_native_fee_tokens() {
    use crate::exchanges::hyperliquid::UserFill;

    let hl_fill = |coin: &str,
                   oid: u64,
                   tid: u64,
                   cloid: Option<&str>,
                   side: &str,
                   sz: &str,
                   px: &str,
                   fee: &str,
                   fee_token: &str| UserFill {
        coin: coin.to_owned(),
        px: px.to_owned(),
        sz: sz.to_owned(),
        side: side.to_owned(),
        time: 1_700_000_200_123,
        oid,
        tid,
        fee: fee.to_owned(),
        fee_token: Some(fee_token.to_owned()),
        crossed: false,
        cloid: cloid.map(str::to_owned),
        closed_pnl: None,
    };

    let mixed_acct = "0xAbCdEf0123456789aBcDeF0123456789AbCdEf01";
    let expected_acct = "0xabcdef0123456789abcdef0123456789abcdef01";

    for (dex, coin, fee_tok, expected_exchange, expected_venue) in [
        ("io", "io:NVDA", "USDC", "entropy_lighter_basis", "entropy"),
        (
            "xyz",
            "xyz:TSLA",
            "USDH",
            "trade_xyz_lighter_basis",
            "trade_xyz",
        ),
    ] {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let cfg = EntropyLighterConfig {
            hl_dex: dex.into(),
            hl_coin: coin.into(),
            lighter_market_id: 37,
            ..Default::default()
        };

        let bad_dir = dir.join("bad_acct");
        let bad_sink = BasisTelemetry::open_with_primary_account_id(
            &bad_dir,
            &cfg,
            110_001,
            Some("not-an-address"),
            8,
            1000.0,
        )
        .unwrap();
        let ok_batch = vec![hl_fill(
            coin,
            501,
            10,
            Some("0x01"),
            "B",
            "1",
            "100",
            "-0.01",
            fee_tok,
        )];
        assert!(!bad_sink.verified_hl_fills(coin, 501, "0x01", true, Decimal::ONE, &ok_batch));
        bad_sink.stopped().await;

        let ok_dir = dir.join("valid");
        let sink = BasisTelemetry::open_with_primary_account_id(
            &ok_dir,
            &cfg,
            110_001,
            Some(mixed_acct),
            8,
            1000.0,
        )
        .unwrap();

        let bad_cases = [
            vec![
                hl_fill(
                    coin,
                    501,
                    10,
                    Some("0x01"),
                    "B",
                    "0.4",
                    "100",
                    "0.01",
                    fee_tok,
                ),
                hl_fill(
                    coin,
                    501,
                    10,
                    Some("0x01"),
                    "B",
                    "0.4",
                    "101",
                    "0.01",
                    fee_tok,
                ),
                hl_fill(coin, 501, 11, None, "B", "0.6", "100", "-0.015", fee_tok),
            ],
            vec![hl_fill(
                coin,
                501,
                10,
                Some("0x01"),
                "A",
                "1",
                "100",
                "0.01",
                fee_tok,
            )],
            vec![hl_fill(
                coin,
                501,
                10,
                Some("0xother"),
                "B",
                "1",
                "100",
                "0.01",
                fee_tok,
            )],
            vec![hl_fill(
                "other:COIN",
                501,
                10,
                Some("0x01"),
                "B",
                "1",
                "100",
                "0.01",
                fee_tok,
            )],
            vec![hl_fill(
                coin,
                501,
                10,
                Some("0x01"),
                "B",
                "0.4",
                "100",
                "0.01",
                fee_tok,
            )],
        ];
        for case in &bad_cases {
            assert!(!sink.verified_hl_fills(coin, 501, "0x01", true, Decimal::ONE, case));
        }

        let good = vec![
            hl_fill(
                coin,
                502,
                20,
                Some("0x02"),
                "B",
                "0.400",
                "100.50",
                "0.010",
                fee_tok,
            ),
            hl_fill(
                coin,
                502,
                20,
                Some("0x02"),
                "B",
                "0.400",
                "100.50",
                "0.010",
                fee_tok,
            ),
            hl_fill(coin, 502, 21, None, "B", "0.6", "100.25", "-0.015", fee_tok),
            hl_fill(
                "other:COIN",
                999,
                99,
                Some("0x02"),
                "A",
                "5",
                "99",
                "0.1",
                fee_tok,
            ),
        ];
        assert!(sink.verified_hl_fills(coin, 502, "0x02", true, Decimal::ONE, &good));
        sink.stopped().await;

        let path = std::fs::read_dir(&ok_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let rows: Vec<Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let kinds: Vec<_> = rows.iter().map(|r| r["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["session", "basis_fill", "basis_fill", "stopped"]);
        assert_eq!(rows[0]["exchange"], expected_exchange);
        assert_eq!(rows[0]["primary_account_id"], expected_acct);
        assert!(rows[0]["account"].is_null());
        for r in &rows[1..3] {
            assert_eq!(r["leg"], "primary");
            assert_eq!(r["venue"], expected_venue);
            assert_eq!(r["evidence_source"], "hl_user_fills");
            assert_eq!(r["account_id"], expected_acct);
            assert_eq!(r["market_id"], "110001");
            assert_eq!(r["order_id"], "502");
            assert_eq!(r["fee_asset"], fee_tok);
            assert_eq!(r["fee_source"], "unknown");
            assert!(r["quote_asset"].is_null());
            assert!(r["fee_usd"].is_null());
        }
        assert_eq!(
            (rows[1]["trade_id"].as_str(), rows[1]["fee_amount"].as_str()),
            (Some("20"), Some("0.01"))
        );
        assert_eq!(
            (rows[2]["trade_id"].as_str(), rows[2]["fee_amount"].as_str()),
            (Some("21"), Some("-0.015"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn shutdown_arcus_evidence_recovers_oid_from_direct_or_fills_without_receipt() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let cfg = EntropyLighterConfig {
        hl_dex: "arcus".into(),
        hl_coin: "TEST-USD".into(),
        lighter_market_id: 37,
        ..Default::default()
    };
    let sink = BasisTelemetry::open(&dir, &cfg, 12, Some(7), 8, 1000.0).unwrap();
    let intent = ArcusLegIntent {
        market_id: 12,
        client_id: "shutdown-ambig".into(),
        side: ArcusSide::Buy,
        qty: Decimal::ONE,
        limit_price: Decimal::from(51),
        sent_at_us: 1_700_000_000_000_000,
        prev_inv_arc: Decimal::ZERO,
    };
    let fills = vec![fill(
        "f-99",
        "arc-oid-99",
        Some("shutdown-ambig"),
        "1",
        "0.02",
    )];
    let direct: Order = serde_json::from_value(json!({
        "orderId":"arc-oid-99","clientId":"shutdown-ambig","marketId":12,"side":"BUY",
        "status":"FILLED","price":"51","originalSize":"1","remainingSize":"0",
        "updatedAt":1700000000500000_u64
    }))
    .unwrap();
    let fills_only = ArcusAccountEvidence {
        direct: None,
        open: &[],
        history: &[],
        fills: &fills,
        position: Decimal::ONE,
    };
    assert_eq!(
        fills_only.resolved_order_id(&intent, None),
        Some("arc-oid-99")
    );

    let direct_evidence = ArcusAccountEvidence {
        direct: Some(&direct),
        open: &[],
        history: &[],
        fills: &fills,
        position: Decimal::ONE,
    };
    let terminal = direct_evidence
        .verify_terminal(
            &intent,
            &ArcusSubmitOutcome::Ambiguous {
                reason: "shutdown reconcile".into(),
            },
            None,
            "USD",
            Some(&sink),
        )
        .unwrap()
        .unwrap();
    assert_eq!(terminal.filled_qty, Decimal::ONE);
    sink.stopped().await;

    let path = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let rows: Vec<Value> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["type"] == "basis_fill")
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["evidence_source"], "arcus_order_fills");
    assert_eq!(rows[0]["order_id"], "arc-oid-99");
    assert_eq!(rows[0]["fee_source"], "reported");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn arcus_shutdown_lookback_expands_beyond_300s_for_older_reservations() {
    let now_ms = 2_000_000_u64;
    // Empty or recent (<300s) orders use the default 300s window.
    assert_eq!(
        crate::runtime::runners::arcus_lighter::shutdown::arcus_shutdown_lookback_us(now_ms, []),
        1_700_000_u64 * 1_000
    );
    assert_eq!(
        crate::runtime::runners::arcus_lighter::shutdown::arcus_shutdown_lookback_us(
            now_ms,
            [1_900_000, 1_950_000]
        ),
        1_700_000_u64 * 1_000
    );
    // Orders older than 300s expand lookback to min(sent_at_ms) - 60s.
    assert_eq!(
        crate::runtime::runners::arcus_lighter::shutdown::arcus_shutdown_lookback_us(
            now_ms,
            [1_400_000, 1_900_000]
        ),
        1_340_000_u64 * 1_000
    );
}

#[test]
fn arcus_lighter_fat_finger_low_limit_valued_at_ref_px_and_reduce_only_exempt() {
    use crate::runtime::live_dispatch::default_live_exposure_ledger;
    use crate::runtime::runners::arcus_lighter::live_exec::{
        LiveLegOrder, reserve_arcus_lighter_leg_intent,
    };
    use crate::strategy::sequential_basis::{
        EntropyLighterConfig, SequentialBasisEngine, SequentialLeg, SequentialLegConstraints,
    };
    use aleph_domain::{LatencyTrace, VirtualClock};
    use aleph_exec::{ExecutionIntentKind, OmsTimeInForce};
    use std::str::FromStr;

    let d = |s: &str| Decimal::from_str(s).unwrap();
    let cfg = EntropyLighterConfig {
        max_notional_usd: 500.0,
        canary_max_order_usd: 500.0,
        canary_max_total_notional_usd: 500.0,
        ..EntropyLighterConfig::default()
    };
    let constraints = SequentialLegConstraints::default();
    let mut engine = SequentialBasisEngine::new(cfg, constraints, 1, 1).unwrap();
    let ledger = default_live_exposure_ledger();
    let clock = VirtualClock::new(10_000);

    // Fat-finger low-price limit ($1) with live ref_px=$200 and qty=4 => $800 > $500 cap.
    for leg in [SequentialLeg::Entropy, SequentialLeg::Lighter] {
        let req = LiveLegOrder {
            leg,
            client_id: "al-fat-finger",
            is_buy: true,
            qty: d("4.00"),
            limit_price: d("1.00"),
            ref_px: d("200.00"),
            reduce_only: false,
            intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
            time_in_force: OmsTimeInForce::Ioc,
            now_ms: 10_000,
            daily_loss_breached: false,
            dms_valid: true,
        };
        let err = reserve_arcus_lighter_leg_intent(
            &mut engine,
            &ledger,
            &clock,
            &req,
            12,
            d("0.01"),
            d("0.01"),
            d("1.00"),
            d("4.00"),
            LatencyTrace::new(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("ExposureCapExceeded"),
            "expected ExposureCapExceeded for {leg:?}, got: {err:#}"
        );
    }

    // ReduceOnlyExit remains exempt even when ref_px exposure exceeds the cap.
    let exit_req = LiveLegOrder {
        leg: SequentialLeg::Entropy,
        client_id: "al-reduce-exit",
        is_buy: false,
        qty: d("4.00"),
        limit_price: d("1.00"),
        ref_px: d("200.00"),
        reduce_only: true,
        intent_kind: ExecutionIntentKind::ReduceOnlyExit,
        time_in_force: OmsTimeInForce::Ioc,
        now_ms: 10_001,
        daily_loss_breached: false,
        dms_valid: false,
    };
    let reserved = reserve_arcus_lighter_leg_intent(
        &mut engine,
        &ledger,
        &clock,
        &exit_req,
        12,
        d("0.01"),
        d("0.01"),
        d("1.00"),
        d("4.00"),
        LatencyTrace::new(),
    )
    .expect("ReduceOnlyExit must stay exempt from exposure cap");
    drop(reserved);
}
