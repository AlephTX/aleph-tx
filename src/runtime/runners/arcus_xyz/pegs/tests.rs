use super::*;
use crate::strategy::arcus_xyz_basis::{arcus_margin_snapshot, hl_margin_snapshot};
use aleph_domain::SystemClock;

const NOW: u64 = 1_700_000_000_000;

fn record(snapshot: &mut PegSnapshot, slot: usize, at: u64, px: f64, id: u64) {
    snapshot.slots[slot].observe(
        Some(Trade {
            source_ms: at,
            max_source_ms: at,
            price: px,
            fair_price: px,
            bid_price: px,
            ask_price: px,
            id,
            cross_legs: None,
        }),
        NOW,
        TailRiskConfig::default().max_future_skew_ms,
    );
}

fn assess(snapshot: &PegSnapshot, now_ms: u64) -> TailRiskAssessment {
    let venues = [
        arcus_margin_snapshot(1000.0, 0.0, None),
        hl_margin_snapshot(1000.0, 0.0, None),
    ];
    snapshot
        .assess(now_ms, &venues, &TailRiskConfig::default())
        .unwrap()
}

#[test]
fn public_trade_payloads_use_exchange_time_and_trade_id() {
    let kraken = json!({"error": [], "result": {"USDGUSD": [["1.001","17",1700000000.125,"b","l","",42]], "last":"opaque"}});
    let trade = MARKETS[0].decode(&kraken).unwrap();
    assert_eq!(
        (trade.source_ms, trade.id, trade.price),
        (NOW + 125, 42, 1.001)
    );
    assert!(MARKETS[2].decode(&kraken).is_none());
    assert!(
        MARKETS[0]
            .decode(&json!({"error":["E"],"result":kraken["result"]}))
            .is_none()
    );
    let bitstamp = json!([{"price":"1.0","tid":"5","date":"1700000000"},
        {"price":"0.99","tid":"7","date":"1700000000"}, {"price":"1.02","tid":"1","date":"1699999999"}]);
    let trade = MARKETS[1].decode(&bitstamp).unwrap();
    assert_eq!((trade.source_ms, trade.id, trade.price), (NOW, 7, 0.99));
    for malformed in [
        json!([]),
        json!([{"price":"NaN","tid":"7","date":"1700000000"}]),
        json!([{"price":"1","tid":7}]),
    ] {
        assert!(MARKETS[1].decode(&malformed).is_none());
    }
}

#[test]
fn independent_fresh_exchange_votes_are_required_for_each_asset() {
    let mut snapshot = PegSnapshot::default();
    for id in [1, 2, 3] {
        record(&mut snapshot, 0, NOW, 1.0, id);
    }
    record(&mut snapshot, 2, NOW, 1.0, 1);
    record(&mut snapshot, 3, NOW, 1.0, 1);
    let risk = assess(&snapshot, NOW);
    assert_eq!(risk.action, TailRiskAction::ReduceOnly);
    assert_eq!(risk.reasons, ["insufficient_peg_quorum:USDG"]);
    record(&mut snapshot, 1, NOW, 1.0, 1);
    assert_eq!(assess(&snapshot, NOW).action, TailRiskAction::Normal);
    let max_age = TailRiskConfig::default().max_peg_age_ms;
    assert_eq!(
        assess(&snapshot, NOW + max_age).action,
        TailRiskAction::Normal
    );
    // Receiving identical trades never renews their exchange timestamps.
    let repeated = snapshot.slots[0].trade;
    snapshot.slots[0].observe(repeated, NOW + max_age + 1, 5000);
    assert_eq!(
        assess(&snapshot, NOW + max_age + 1).action,
        TailRiskAction::ReduceOnly
    );
}

#[test]
fn future_and_regressing_trade_times_cannot_vote_and_failed_polls_preserve_halts() {
    let mut snapshot = PegSnapshot::default();
    for index in 0..4 {
        record(&mut snapshot, index, NOW, 1.0, 10);
    }
    let skew = TailRiskConfig::default().max_future_skew_ms;
    record(&mut snapshot, 1, NOW + skew + 1, 1.0, 11);
    assert_eq!(
        assess(&snapshot, NOW + skew + 1).action,
        TailRiskAction::ReduceOnly
    );
    record(&mut snapshot, 1, NOW - 1, 1.0, 12);
    assert_eq!(assess(&snapshot, NOW).action, TailRiskAction::ReduceOnly);
    record(&mut snapshot, 0, NOW, 0.95, 11);
    snapshot.slots[0].observe(None, NOW, skew);
    let risk = assess(&snapshot, NOW);
    assert_eq!(risk.action, TailRiskAction::HaltAndFlatten);
    assert!(
        risk.reasons
            .contains(&"stablecoin_depeg_halt:USDG".to_string())
    );
    assert!(
        risk.reasons
            .contains(&"insufficient_peg_quorum:USDG".to_string())
    );
}

#[tokio::test]
async fn disabled_legacy_feed_and_preflight_remain_reduce_only() {
    let rx = start_feed(false, 0, SystemClock).unwrap();
    assert!(rx.has_changed().is_err());
    let preflight = probe_once(false, 0, &SystemClock).await.unwrap();
    for snapshot in [*rx.borrow(), preflight] {
        let risk = assess(&snapshot, NOW);
        assert_eq!(risk.action, TailRiskAction::ReduceOnly);
        assert!(
            risk.reasons
                .contains(&"missing_peg_coverage:USDC".to_string())
        );
    }
}

#[tokio::test]
async fn entry_admitted_at_decision_is_blocked_at_dispatch_when_quorum_disappears() {
    use super::super::live_exec::{DispatchLoopStep, ShutdownSignalProbe, dispatch_live_action};
    use super::super::live_gates::check_tail_risk_gate;
    use super::super::live_reconcile::LiveStaticCtx;
    use super::super::tests::seq::setup_test_env;
    use crate::runtime::app_harness::ShutdownLatch;
    use crate::runtime::live_dispatch::default_live_exposure_ledger;
    use crate::strategy::arcus_xyz_basis::BasisAction;
    use std::sync::{Arc, Mutex};
    let root = std::env::temp_dir().join(format!("xyz-peg-check-{}", uuid::Uuid::new_v4()));
    let (cfg, handles, journal, gateway, mut state, valuation) = setup_test_env(
        "http://127.0.0.1:1".into(),
        "http://127.0.0.1:1".into(),
        &root,
        100.into(),
        101.into(),
        100.into(),
        101.into(),
    );
    let clock = SystemClock;
    let now = clock.now_unix_ms();
    let mut snapshot = PegSnapshot::default();
    for slot in &mut snapshot.slots {
        slot.observe(
            Some(Trade {
                price: 1.0,
                fair_price: 1.0,
                bid_price: 1.0,
                ask_price: 1.0,
                source_ms: now,
                max_source_ms: now,
                id: 42,
                cross_legs: None,
            }),
            now,
            0,
        );
    }
    let (tx, pegs) = watch::channel(snapshot);
    let ctx = LiveStaticCtx {
        pegs,
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        exposure_ledger: default_live_exposure_ledger(),
        telemetry: None,
        session_start_equity: 1000.0,
        gateway: &gateway,
        clock: &clock,
        shutdown_done: std::sync::atomic::AtomicBool::new(false),
        defer_shutdown_to_portfolio: None,
    };
    let entry = BasisAction::EnterPairIoc {
        direction_arcus_buy: true,
        qty: 1.into(),
        arcus_limit_px: 101.into(),
        xyz_limit_px: 100.into(),
        raw_edge_bp: 20.0,
        req_edge_bp: 5.0,
        brake_scale: 1.0,
    };
    assert!(
        !check_tail_risk_gate(&ctx, &mut state, &valuation, &entry, now, true, false)
            .await
            .unwrap()
    );
    tx.send_modify(|snapshot| {
        snapshot.slots[1].observe(None, now, 0);
        snapshot.slots[4].observe(None, now, 0);
    });
    let probe = ShutdownSignalProbe {
        latch: &ShutdownLatch::new(),
        signal_name: &Arc::new(Mutex::new("test")),
        panic_flag: &std::sync::atomic::AtomicBool::new(false),
    };
    let before = std::fs::read(&cfg.journal_path).unwrap();
    let step = dispatch_live_action(&ctx, &mut state, &valuation, entry, now, true, &probe)
        .await
        .unwrap();
    assert!(matches!(step, DispatchLoopStep::Continue));
    assert_eq!(std::fs::read(&cfg.journal_path).unwrap(), before);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_profile_omitting_public_peg_option_deserializes_disabled() {
    let example = include_str!("../../../../../config.arcus_xyz_basis.example.toml");
    let legacy = example.replace("live_peg_sources_enabled = false", "");
    let cfg: crate::strategy::arcus_xyz_basis::ArcusXyzBasisConfig =
        toml::from_str(&legacy).unwrap();
    assert!(!cfg.live_peg_sources_enabled);
}

#[test]
fn enabling_real_peg_inputs_enforces_the_topology_policy_even_on_direct_canary_start() {
    let mut cfg = super::super::tests::example_cfg();
    cfg.dry_run = false;
    cfg.live_peg_sources_enabled = true;
    cfg.tail_risk.depeg_reduce_only_bps = 31.0;
    assert!(
        cfg.validate_canary_caps()
            .unwrap_err()
            .to_string()
            .contains("depeg_reduce_only_bps")
    );
    cfg.tail_risk.depeg_reduce_only_bps = 30.0;
    cfg.tail_risk.depeg_halt_bps = 76.0;
    assert!(
        cfg.validate_canary_caps()
            .unwrap_err()
            .to_string()
            .contains("depeg_halt_bps")
    );
}

#[tokio::test]
async fn public_probe_http_failures_invalid_json_and_oversize_never_supply_votes() {
    use super::super::tests::seq::spawn_mock_json;
    use aleph_domain::VirtualClock;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let faults = Arc::new(AtomicBool::new(false));
    let enabled = Arc::clone(&faults);
    let (url, server) = spawn_mock_json(move |path, _| {
        if enabled.load(Ordering::Relaxed) {
            match path {
                "/0" => return (503, "Unavailable", "{}".into()),
                "/1" => return (200, "OK", "<html>".into()),
                "/2" => return (200, "OK", "x".repeat(MAX_BODY_BYTES + 1)),
                _ => {}
            }
        }
        let body = match path {
            "/0" => json!({"error":[],"result":{"USDGUSD":[["1.0","5",1700000000,"b","l","",42]],"last":"123"}}),
            "/2" => json!({"error":[],"result":{"USDCUSD":[["1.0","5",1700000000,"b","l","",43]],"last":"124"}}),
            "/1" | "/3" => json!([{"date":"1700000000","price":"1.0","tid":"123","amount":"2","type":"1"}]),
            _ => panic!("unexpected request"),
        };
        (200, "OK", body.to_string())
    }).await;
    let urls: [String; 4] = std::array::from_fn(|i| format!("{url}/{i}"));
    let markets: [Market<'_>; 4] = std::array::from_fn(|i| Market {
        url: &urls[i],
        fallback_url: None,
        ticker_url: None,
        ..MARKETS[i]
    });
    let client = build_http_client(&HttpRestConfig::default()).unwrap();
    let clock = VirtualClock::new(NOW);
    let complete = probe_markets(&markets, &client, 0, &clock).await;
    assert_eq!(assess(&complete, NOW).action, TailRiskAction::Normal);
    faults.store(true, Ordering::Relaxed);
    let partial = probe_markets(&markets, &client, 0, &clock).await;
    let coverage = partial.coverage(NOW, &TailRiskConfig::default());
    assert_eq!(coverage["fresh_sources"], json!({"USDG":0,"USDC":1}));
    assert_eq!(assess(&partial, NOW).action, TailRiskAction::ReduceOnly);
    server.abort();
}

#[tokio::test]
async fn bitstamp_minute_first_falls_back_to_hour_only_when_empty() {
    use super::super::tests::seq::spawn_mock_json;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    let hour_hits = Arc::new(AtomicUsize::new(0));
    let minute_empty = Arc::new(AtomicBool::new(false));
    let hour_hits_srv = Arc::clone(&hour_hits);
    let minute_empty_srv = Arc::clone(&minute_empty);
    let (base, server) = spawn_mock_json(move |path, _| match path {
        "/minute" => {
            if minute_empty_srv.load(Ordering::Relaxed) {
                (200, "OK", "[]".into())
            } else {
                (
                    200,
                    "OK",
                    json!([{"date":"1700000001","price":"1.0001","tid":"88"}]).to_string(),
                )
            }
        }
        "/hour" => {
            hour_hits_srv.fetch_add(1, Ordering::Relaxed);
            (
                200,
                "OK",
                json!([{"date":"1700000000","price":"0.9999","tid":"77"}]).to_string(),
            )
        }
        _ => panic!("unexpected path {path}"),
    })
    .await;
    let minute_url = format!("{base}/minute");
    let hour_url = format!("{base}/hour");
    let market = Market {
        exchange: Exchange::Bitstamp,
        asset: "USDC",
        url: &minute_url,
        fallback_url: Some(&hour_url),
        ticker_url: None,
    };
    let client = build_http_client(&HttpRestConfig::default()).unwrap();
    let t1 = market.fetch(&client).await.unwrap();
    assert_eq!(t1.id, 88);
    assert_eq!(hour_hits.load(Ordering::Relaxed), 0);

    minute_empty.store(true, Ordering::Relaxed);
    let t2 = market.fetch(&client).await.unwrap();
    assert_eq!(t2.id, 77);
    assert_eq!(hour_hits.load(Ordering::Relaxed), 1);
    server.abort();
}

#[test]
fn bitstamp_ticker_and_okx_cross_usd_decode_conservatively_and_reject_wide_books() {
    let bs_ok = json!({"timestamp":"1700000000","bid":"0.9999","ask":"1.0000"});
    let t = decode_bitstamp_ticker(&bs_ok).expect("bs ticker");
    assert_eq!(t.source_ms, NOW);
    assert!((t.price - 0.9999).abs() < 1e-12);

    // Wide >25 bps spread must never vote.
    let bs_wide = json!({"timestamp":"1700000000","bid":"0.9950","ask":"1.0010"});
    assert!(decode_bitstamp_ticker(&bs_wide).is_none());

    let leg1 =
        json!({"code":"0","data":[{"bidPx":"1.0007","askPx":"1.0008","ts":"1700000005000"}]});
    let leg2 =
        json!({"code":"0","data":[{"bidPx":"0.99925","askPx":"0.99926","ts":"1700000002000"}]});
    let cross = decode_okx_cross_usd(&leg1, &leg2).expect("okx cross");
    // Must take older timestamp across both legs and conservative price.
    assert_eq!(cross.source_ms, 1_700_000_002_000);
    assert!((cross.price - 1.0).abs() < 0.0002);

    // Wide implied cross spread (>25 bps) rejected.
    let leg1_wide =
        json!({"code":"0","data":[{"bidPx":"0.9900","askPx":"1.0050","ts":"1700000005000"}]});
    assert!(decode_okx_cross_usd(&leg1_wide, &leg2).is_none());
}

#[test]
fn bitstamp_and_okx_supply_independent_usdg_quorum_when_kraken_is_quiet() {
    let mut snapshot = PegSnapshot::default();
    // Kraken USDG (slot 0) absent; Bitstamp USDG (slot 1) + OKX USDG (slot 4) fresh;
    // Kraken USDC (slot 2) + Bitstamp USDC (slot 3) fresh.
    record(&mut snapshot, 1, NOW, 0.99999, 1);
    record(&mut snapshot, 2, NOW, 1.0, 1);
    record(&mut snapshot, 3, NOW, 1.0, 1);
    record(&mut snapshot, 4, NOW, 0.99996, 1);
    assert_eq!(assess(&snapshot, NOW).action, TailRiskAction::Normal);
    let cov = snapshot.coverage(NOW, &TailRiskConfig::default());
    assert_eq!(cov["fresh_sources"], json!({"USDG": 2, "USDC": 2}));
}

#[test]
fn fx_quote_for_enforces_two_source_quorum_uses_median_pricing_and_preserves_worst_depeg() {
    let mut snapshot = PegSnapshot::default();
    // Only 1 USDG source -> quorum not met -> None.
    record(&mut snapshot, 1, NOW, 0.9998, 1);
    record(&mut snapshot, 2, NOW, 1.0000, 1);
    record(&mut snapshot, 3, NOW, 0.9999, 1);
    assert!(
        snapshot
            .fx_quote_for("USDG", "USDC", NOW, 60_000, 5_000)
            .is_none()
    );

    // Add 2nd independent USDG source (OKX): valuation multiplier uses unbiased median
    // (0.9996 for USDG, 0.99995 for USDC), while worst_depeg_bps preserves full 6.0 bp worst excursion.
    record(&mut snapshot, 4, NOW - 2_000, 0.9994, 1);
    let q = snapshot
        .fx_quote_for("USDG", "USDC", NOW, 60_000, 5_000)
        .expect("quorum met");
    assert!((q.primary_usd - 0.9996).abs() < 1e-12);
    assert!((q.hedge_usd - 0.99995).abs() < 1e-12);
    assert!((q.max_depeg_bps() - 6.0).abs() < 1e-9);
    assert_eq!(q.observed_at_ms, NOW - 2_000);

    // Add 3rd USDG source (Kraken @ 0.9999) + wide-BBO Bitstamp ticker (0.9960 / 0.9980 ->
    // worst 40 bp depeg, fair mid 0.9970): 3-source median stays anchored near Kraken/OKX without
    // jumping to the extreme 0.9960 bid, while max_depeg_bps() still flags the full 40 bp depeg!
    record(&mut snapshot, 0, NOW, 0.9999, 1);
    let bs_wide_but_ok = json!({"timestamp":"1700000001","bid":"0.9960","ask":"0.9980"});
    let bs_trade = decode_bitstamp_ticker(&bs_wide_but_ok).expect("20bp spread accepted");
    assert_eq!(bs_trade.id, 0);
    assert!((bs_trade.price - 0.9960).abs() < 1e-12);
    assert!((bs_trade.fair_price - 0.9970).abs() < 1e-12);
    snapshot.slots[1].observe(Some(bs_trade), NOW + 1_000, 5_000);
    let q3 = snapshot
        .fx_quote_for("USDG", "USDC", NOW + 1_000, 60_000, 5_000)
        .expect("3-source quorum");
    // Median of [0.9970, 0.9994, 0.9999] is 0.9994; sided bid/ask stay ordered around mid.
    assert!((q3.primary_usd - 0.9994).abs() < 1e-12);
    assert!((q3.primary_bid_usd.unwrap() - 0.9994).abs() < 1e-12);
    assert!((q3.primary_ask_usd.unwrap() - 0.9994).abs() < 1e-12);
    // Conservative depeg alarm still reports full 40.0 bp (> 30 bp reduce-only threshold!).
    assert!((q3.max_depeg_bps() - 40.0).abs() < 1e-9);

    // Same-second real Bitstamp trade (`tid > 0`) cleanly supersedes ticker (`id = 0`).
    let bs_real_same_sec = Trade {
        source_ms: NOW + 1_000,
        max_source_ms: NOW + 1_000,
        price: 0.9997,
        fair_price: 0.9997,
        bid_price: 0.9997,
        ask_price: 0.9997,
        id: 400_000_123,
        cross_legs: None,
    };
    snapshot.slots[1].observe(Some(bs_real_same_sec), NOW + 1_000, 5_000);
    assert_eq!(snapshot.slots[1].status, SourceStatus::Accepted);

    // OKX cross-USD: unchanged leg1 (`ts1`) + advancing/depegging leg2 (`ts2`) MUST advance,
    // while future `ts2` fails closed without poisoning `Slot`, and regressing `ts2` rejects
    // even when `ts1` ticks forward.
    let okx_l1 =
        json!({"code":"0","data":[{"bidPx":"1.0000","askPx":"1.0001","ts":"1700000000000"}]});
    let okx_l1_next =
        json!({"code":"0","data":[{"bidPx":"1.0000","askPx":"1.0001","ts":"1700000002000"}]});
    let okx_l2_a =
        json!({"code":"0","data":[{"bidPx":"0.9999","askPx":"1.0000","ts":"1700000005000"}]});
    let okx_l2_future =
        json!({"code":"0","data":[{"bidPx":"1.0000","askPx":"1.0001","ts":"1700000099000"}]});
    let okx_l2_depeg =
        json!({"code":"0","data":[{"bidPx":"0.9950","askPx":"0.9951","ts":"1700000015000"}]});
    let okx_l2_regressed =
        json!({"code":"0","data":[{"bidPx":"0.9999","askPx":"1.0000","ts":"1700000010000"}]});
    let mut okx_slot = Slot::default();
    let t_a = decode_okx_cross_usd(&okx_l1, &okx_l2_a).unwrap();
    okx_slot.observe(Some(t_a), NOW + 5_000, 5_000);
    assert_eq!(okx_slot.status, SourceStatus::Accepted);

    // Future leg2 timestamp must be rejected as FutureTimestamp and must NOT poison okx_slot.
    let t_future = decode_okx_cross_usd(&okx_l1, &okx_l2_future).unwrap();
    okx_slot.observe(Some(t_future), NOW + 6_000, 5_000);
    assert_eq!(okx_slot.status, SourceStatus::FutureTimestamp);
    assert_eq!(okx_slot.trade, Some(t_a));

    // Leg2 real depeg after rejected future sample still cleanly advances.
    let t_depeg = decode_okx_cross_usd(&okx_l1, &okx_l2_depeg).unwrap();
    assert_eq!(t_depeg.source_ms, 1_700_000_000_000);
    assert_eq!(t_depeg.max_source_ms, 1_700_000_015_000);
    assert_eq!(t_depeg.id, 1_700_000_015_000);
    okx_slot.observe(Some(t_depeg), NOW + 15_000, 5_000);
    assert_eq!(okx_slot.status, SourceStatus::Accepted);
    assert!((okx_slot.trade.unwrap().price - 0.9950).abs() < 1e-4);

    // Regressing leg2 must reject both when leg1 is unchanged AND when leg1 ticks forward.
    okx_slot.observe(Some(t_a), NOW + 16_000, 5_000);
    assert_eq!(okx_slot.status, SourceStatus::RegressingOrConflictingTrade);
    let t_leg2_back = decode_okx_cross_usd(&okx_l1_next, &okx_l2_regressed).unwrap();
    okx_slot.observe(Some(t_leg2_back), NOW + 16_000, 5_000);
    assert_eq!(okx_slot.status, SourceStatus::RegressingOrConflictingTrade);

    // Once OKX quote ages past max_age_ms, check 2-source quorum drop when only 1 fresh source remains.
    assert!(
        snapshot
            .fx_quote_for("USDG", "USDC", NOW + 61_000, 60_000, 5_000)
            .is_none()
    );
}

#[test]
fn pair_feed_loses_seed_votes_and_requires_fresh_recovery() {
    const MAX_AGE: u64 = 60_000;
    const SKEW: u64 = 5_000;
    let mut initial = PegSnapshot::default();
    for index in 0..4 {
        record(&mut initial, index, NOW, 1.0, 1);
    }
    let (tx, rx) = watch::channel(initial);
    let quote = |at| current_fx_quote(&rx, "USDG", "USDC", at, MAX_AGE, SKEW);
    assert_eq!(quote(NOW).expect("initial quorum").observed_at_ms, NOW);

    // The old probe still looks healthy by age, but a failed poll has revoked its vote.
    tx.send_modify(|s| s.slots[0].observe(None, NOW + 1, SKEW));
    assert!(
        initial
            .fx_quote_for("USDG", "USDC", NOW + 1, MAX_AGE, SKEW)
            .is_some()
    );
    assert!(quote(NOW + 1).is_none());
    tx.send_modify(|s| record(s, 0, NOW - 1, 1.0, 2));
    assert!(quote(NOW + 2).is_none(), "regressing trade");
    tx.send_modify(|s| record(s, 0, NOW + 3, 0.995, 3));
    assert!(quote(NOW + 3).expect("depeg visible").max_depeg_bps() > 30.0);
    tx.send_modify(|s| record(s, 0, NOW + 4, 0.9998, 4));
    let recovered = quote(NOW + 4).expect("new USDG quorum");
    assert!((recovered.primary_usd - 0.9999).abs() < 1e-12);
    assert_eq!(recovered.observed_at_ms, NOW);
    tx.send_modify(|s| record(s, 2, NOW + SKEW + 1, 1.0, 2));
    assert!(
        quote(NOW + SKEW + 1).is_none(),
        "future USDC poll cannot age into a vote"
    );
    tx.send_modify(|s| record(s, 2, NOW + 5, 1.0, 3));
    assert!(quote(NOW + SKEW + 1).is_some());
    assert!(quote(NOW + MAX_AGE).is_some());
    assert!(quote(NOW + MAX_AGE + 1).is_none());
    drop(tx);
    assert!(
        quote(NOW + MAX_AGE).is_none(),
        "closed feed at the same age"
    );
}

#[test]
fn two_of_three_fresh_quorum_tolerates_healthy_quiet_third_exchange_but_retains_depegs() {
    let mut snapshot = PegSnapshot::default();
    // Both USDG (slots 1, 4) and USDC (slots 3, 5) have 2 fresh independent exchanges.
    record(&mut snapshot, 1, NOW, 0.99999, 1);
    record(&mut snapshot, 4, NOW, 1.00005, 1);
    record(&mut snapshot, 3, NOW, 0.99985, 1);
    record(&mut snapshot, 5, NOW, 1.00002, 1);
    // 3rd redundant exchange (Kraken USDG slot 0 & Kraken USDC slot 2) went quiet > 60s ago with healthy print.
    let stale_at = NOW - TailRiskConfig::default().max_peg_age_ms - 5_000;
    record(&mut snapshot, 0, stale_at, 0.9999, 1);
    record(&mut snapshot, 2, stale_at, 0.9998, 1);
    assert_eq!(assess(&snapshot, NOW).action, TailRiskAction::Normal);

    // If that stale 3rd source had observed a real >=30 bps depeg, it MUST NOT be ignored!
    record(&mut snapshot, 0, stale_at, 0.9950, 2);
    assert_eq!(assess(&snapshot, NOW).action, TailRiskAction::ReduceOnly);
}

#[test]
fn okx_cross_usd_enforces_per_leg_monotonicity_across_fast_slow_leg_swaps_and_quorum() {
    let ticker = |offset: u64, bid: &str, ask: &str| json!({"code":"0","data":[{"bidPx":bid,"askPx":ask,"ts":(NOW + offset).to_string()}]});
    let mut snapshot = PegSnapshot::default();
    // Seed 1 other USDG source (Bitstamp slot 1) + 2 USDC sources (slots 2, 3) so OKX (slot 4)
    // is the deciding 2nd source for USDG quorum.
    record(&mut snapshot, 1, NOW + 1_000, 1.0, 1);
    record(&mut snapshot, 2, NOW + 1_000, 1.0, 1);
    record(&mut snapshot, 3, NOW + 1_000, 1.0, 1);

    // Initial OKX legs: (1000, 1.0000) x (1100, 0.9900) -> Accepted, quorum met.
    let initial = decode_okx_cross_usd(
        &ticker(1_000, "1.0000", "1.0000"),
        &ticker(1_100, "0.9900", "0.9900"),
    )
    .unwrap();
    snapshot.slots[4].observe(Some(initial), NOW + 1_100, 0);
    assert_eq!(snapshot.slots[4].status, SourceStatus::Accepted);
    assert!(snapshot.slots[4].fresh(NOW + 1_100, &TailRiskConfig::default()));
    assert!(
        snapshot
            .fx_quote_for("USDG", "USDC", NOW + 1_100, 60_000, 0)
            .is_some()
    );

    // Swap fast/slow legs while leg2 regresses 50ms: (1000, 1100) -> (1200, 1050).
    // Even though (min, max) both increase (1000->1050, 1100->1200), leg2 regressed -> REJECTED!
    let flipped = decode_okx_cross_usd(
        &ticker(1_200, "1.0000", "1.0000"),
        &ticker(1_050, "1.0000", "1.0000"),
    )
    .unwrap();
    snapshot.slots[4].observe(Some(flipped), NOW + 1_200, 0);
    assert_eq!(
        snapshot.slots[4].status,
        SourceStatus::RegressingOrConflictingTrade
    );
    assert!(!snapshot.slots[4].fresh(NOW + 1_200, &TailRiskConfig::default()));
    assert!((snapshot.slots[4].trade.unwrap().price - 0.9900).abs() < 1e-12);
    // Anomalous OKX slot loses its quorum vote and cannot participate in fx_quote_for.
    assert!(
        snapshot
            .fx_quote_for("USDG", "USDC", NOW + 1_200, 60_000, 0)
            .is_none()
    );

    // Same-timestamp conflicting price on leg1 while leg2 advances must also reject!
    let conflict_l1 = decode_okx_cross_usd(
        &ticker(1_000, "0.9990", "0.9990"),
        &ticker(1_250, "0.9950", "0.9950"),
    )
    .unwrap();
    snapshot.slots[4].observe(Some(conflict_l1), NOW + 1_250, 0);
    assert_eq!(
        snapshot.slots[4].status,
        SourceStatus::RegressingOrConflictingTrade
    );

    // Legitimate single-leg advance (leg1 unchanged at 1000/1.0000, leg2 advances to 1300/0.9998)
    // cleanly recovers the slot and restores quorum.
    let valid_single_leg = decode_okx_cross_usd(
        &ticker(1_000, "1.0000", "1.0000"),
        &ticker(1_300, "0.9998", "0.9998"),
    )
    .unwrap();
    snapshot.slots[4].observe(Some(valid_single_leg), NOW + 1_300, 0);
    assert_eq!(snapshot.slots[4].status, SourceStatus::Accepted);
    assert!(
        snapshot
            .fx_quote_for("USDG", "USDC", NOW + 1_300, 60_000, 0)
            .is_some()
    );

    // Legitimate fast/slow leg swap with non-regressing timestamps (1000,1300) -> (1400,1300) succeeds.
    let valid_swap = decode_okx_cross_usd(
        &ticker(1_400, "1.0001", "1.0001"),
        &ticker(1_300, "0.9998", "0.9998"),
    )
    .unwrap();
    snapshot.slots[4].observe(Some(valid_swap), NOW + 1_400, 0);
    assert_eq!(snapshot.slots[4].status, SourceStatus::Accepted);
}
