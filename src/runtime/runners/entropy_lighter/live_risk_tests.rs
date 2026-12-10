use super::live_risk::{
    LIGHTER_EQUITY_EMERGENCY_CONFIRM_NS, PeriodicRiskState, apply_tail_risk_assessment,
    evaluate_live_tail_risk, evaluate_periodic_risk_with_url, evaluate_synced_daily_loss_with_url,
};
use super::venues::{
    L1IsolationCheck, LighterMarketDetail, LiveHandles, LiveRefreshSnapshot,
    fetch_lighter_hourly_funding_bps,
};
use super::ws_state::{EntropyLighterWsBundle, fetch_lighter_funding_waf_aware};
use crate::daily_loss::DailyLossGuard;
use crate::exchanges::hyperliquid::{
    AccountState as HlAccountState, AssetPosition, HyperliquidInfo, HyperliquidTrading,
    MarginSummary, Network as HlNetwork, PerpAsset, PerpMarket as HlPerpMarket, Position,
};
use crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker;
use crate::exchanges::lighter::trading::{
    LighterCredentials, LighterDomain, LighterTrading, PositionEvidence,
};
use crate::order_tracker::OrderTracker;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLegConstraints};
use crate::strategy::tail_risk::TailRiskAction;
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn build_handles(hl_url: String, waf_breaker: Arc<RestWafCircuitBreaker>) -> LiveHandles {
    let cfg = EntropyLighterConfig {
        ws_first_execution: false,
        clip_usd: 20.0,
        max_notional_usd: 20.0,
        allocated_capital_usd: 140.0,
        daily_loss_limit_pct: 0.0143,
        ..Default::default()
    };

    let hl_info = HyperliquidInfo::new(HlNetwork::Testnet)
        .unwrap()
        .with_test_url(hl_url);
    let hl_trading = HyperliquidTrading::unsigned_for_test(hl_info.clone());
    let hl_market = HlPerpMarket {
        asset: PerpAsset {
            name: cfg.hl_coin.clone(),
            sz_decimals: 3,
            max_leverage: 20,
            is_delisted: false,
            growth_mode: None,
            deployer_fee_scale: None,
        },
        asset_id: 120_003,
        collateral_token: None,
        mark_price: Decimal::new(100, 0),
        oracle_price: Decimal::new(100, 0),
        hourly_funding: Decimal::ZERO,
        open_interest: Decimal::new(10_000, 0),
    };
    let mut lt_env = BTreeMap::new();
    lt_env.insert("LIGHTER_ACCOUNT_INDEX".to_owned(), "1".to_owned());
    lt_env.insert(
        "LIGHTER_PRIVATE_KEY".to_owned(),
        format!("0x{}", "11".repeat(40)),
    );
    lt_env.insert("LIGHTER_API_KEY_INDEX".to_owned(), "2".to_owned());
    lt_env.insert("LIGHTER_CHAIN_ID".to_owned(), "300".to_owned());
    let creds = LighterCredentials::from_env(|k| lt_env.get(k).cloned()).unwrap();

    LiveHandles {
        cfg,
        hl_account: "0x1111111111111111111111111111111111111111".to_owned(),
        hl_user_abstraction: None,
        hl_initial_time_ms: 10_000,
        hl_info,
        hl_trading,
        hl_market,
        lighter_domain: LighterDomain::CoreTestnet,
        lighter_detail: LighterMarketDetail {
            market_id: 110,
            symbol: "NVDA".to_owned(),
            market_type: "perp".to_owned(),
            status: "active".to_owned(),
            size_decimals: 3,
            price_decimals: 3,
        },
        lighter_creds: creds,
        lighter_trading: None,
        lighter_tracker: Arc::new(OrderTracker::new()),
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        constraints: SequentialLegConstraints::default(),
        l1_isolation: L1IsolationCheck {
            isolated: true,
            warning: None,
        },
        hl_equity_usd: 100.0,
        lighter_equity_usd: 40.0,
        lighter_margin_used_usd: Some(5.0),
        lighter_account_type: Some(0),
        lighter_transaction_time: 10_000,
        shm_verified: false,
        flat_start_verified: true,
        ws: EntropyLighterWsBundle::disabled_with_breaker(waf_breaker),
    }
}

async fn spawn_raw_http_server<F>(
    handler: F,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
where
    F: Fn(&str) -> (String, String, String) + Send + Sync + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            let hits_bg = Arc::clone(&hits_bg);
            tokio::spawn(async move {
                hits_bg.fetch_add(1, Ordering::AcqRel);
                let mut reader = BufReader::new(sock);
                let mut req = String::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                    req.push_str(&line);
                    if line.trim().is_empty() {
                        break;
                    }
                }
                if content_len > 0 {
                    let mut body_buf = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body_buf).await;
                    req.push_str(&String::from_utf8_lossy(&body_buf));
                }
                let (status_line, extra_hdrs, body) = h(&req);
                let raw = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n{extra_hdrs}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = reader.get_mut().write_all(raw.as_bytes()).await;
                let _ = reader.get_mut().shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), hits, task)
}

fn hl_state(eq: &str, margin_used: &str, szi: &str, liq_px: Option<&str>) -> HlAccountState {
    HlAccountState {
        margin_summary: MarginSummary {
            account_value: eq.to_owned(),
            total_ntl_pos: "20.0".to_owned(),
            total_margin_used: margin_used.to_owned(),
        },
        asset_positions: vec![AssetPosition {
            position: Position {
                coin: EntropyLighterConfig::default().hl_coin,
                szi: szi.to_owned(),
                entry_px: Some("100.0".to_owned()),
                unrealized_pnl: "0.0".to_owned(),
                liquidation_px: liq_px.map(str::to_owned),
            },
        }],
        withdrawable: eq.to_owned(),
        time: 20_000,
    }
}

#[tokio::test]
async fn funding_waf_aware_trips_on_202_waf_header_and_blocks_followup_rest() {
    let breaker = RestWafCircuitBreaker::new();
    let (lt_url, lt_hits, lt_srv) = spawn_raw_http_server(|_req| {
        (
            "202 Accepted".to_owned(),
            "x-amzn-waf-action: captcha\r\n".to_owned(),
            r#"{"funding_rates":[]}"#.to_owned(),
        )
    })
    .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let first =
        fetch_lighter_hourly_funding_bps(&client, &lt_url, 110, Some(&breaker), 5_000).await;
    assert!(first.is_err());
    assert!(breaker.is_tripped());
    assert_eq!(lt_hits.load(Ordering::Acquire), 1);

    let (hl_url, _, hl_srv) =
        spawn_raw_http_server(|_| ("200 OK".to_owned(), "".to_owned(), "{}".to_owned())).await;
    let handles = build_handles(hl_url, breaker);
    assert!(
        fetch_lighter_funding_waf_aware(&handles, 6_000)
            .await
            .is_none()
    );
    assert_eq!(lt_hits.load(Ordering::Acquire), 1);

    lt_srv.abort();
    hl_srv.abort();
}

#[tokio::test]
async fn throttled_hl_drop_triggers_lighter_confirm_and_avoids_false_breach() {
    let hl_dex = EntropyLighterConfig::default().hl_dex;
    let (hl_url, hl_hits, hl_srv) = spawn_raw_http_server(move |req| {
        let acct_val = if req.contains(&format!("\"dex\":\"{hl_dex}\"")) {
            "96.0"
        } else {
            "0.0"
        };
        (
            "200 OK".to_owned(),
            "".to_owned(),
            json!({
                "marginSummary": {"accountValue": acct_val, "totalNtlPos": "20.0", "totalMarginUsed": "4.0"},
                "assetPositions": [],
                "withdrawable": "92.0",
                "time": 21_000
            })
            .to_string(),
        )
    })
    .await;
    let (lt_url, lt_hits, lt_srv) = spawn_raw_http_server(|req| {
        if req.contains("/api/v1/account?") {
            (
                "200 OK".to_owned(),
                "".to_owned(),
                json!({
                    "code": 200,
                    "accounts": [{
                        "index": 1,
                        "account_type": 0,
                        "total_asset_value": "44.0",
                        "available_balance": "40.0",
                        "positions": [],
                        "transaction_time": 21_000
                    }]
                })
                .to_string(),
            )
        } else {
            (
                "200 OK".to_owned(),
                "".to_owned(),
                json!({"position": {"position": "0", "sign": 1}}).to_string(),
            )
        }
    })
    .await;

    let breaker = RestWafCircuitBreaker::new();
    let handles = build_handles(hl_url, breaker);
    let lt = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 110, None, None);
    let mut dl = DailyLossGuard::open(None, 0.0143, 140.0, 100).unwrap();

    // Unsynced HL -$4.0 drop against stale lt_eq=$40 => provisional=$136 (< $138 budget),
    // so emergency Lighter confirmation runs and finds lt_eq=$44 => synced total $140 => no breach!
    let stale_snap = LiveRefreshSnapshot {
        dex_state: hl_state("96.0", "4.0", "-0.2", Some("500.0")),
        hl_equity_usd: 96.0,
        lt_pos: PositionEvidence {
            account_index: 1,
            market_id: 110,
            position: Decimal::ZERO,
            transaction_time: Some(20_000),
            requested_at: Instant::now(),
            received_at: Instant::now(),
        },
        lt_equity_usd: 40.0,
        lt_equity_fresh: false,
        lt_margin_used_usd: None,
    };
    let mut last_lt_rest_ns = 0_u64;
    let res = evaluate_synced_daily_loss_with_url(
        &handles,
        &lt,
        &lt_url,
        &handles.cfg,
        &stale_snap,
        &mut dl,
        100,
        21_000,
        LIGHTER_EQUITY_EMERGENCY_CONFIRM_NS + 1,
        &mut last_lt_rest_ns,
        40.0,
        Some(4.0),
        100.0,
    )
    .await
    .unwrap();
    assert!(res.lt_equity_synced);
    assert!((res.lt_eq - 44.0).abs() < 1e-9);
    assert!((dl.peak_equity() - 140.0).abs() < 1e-9);
    assert_eq!(dl.brake_tier(), 0);
    assert_eq!(lt_hits.load(Ordering::Acquire), 2);
    assert_eq!(hl_hits.load(Ordering::Acquire), 2);

    // Next check: confirm returns a genuine combined -$3.0 loss ($96 + $41 = $137 < $138) => breaches!
    let (lt2_url, _, lt2_srv) = spawn_raw_http_server(|req| {
        if req.contains("/api/v1/account?") {
            (
                "200 OK".to_owned(),
                "".to_owned(),
                json!({
                    "code": 200,
                    "accounts": [{
                        "index": 1,
                        "account_type": 0,
                        "total_asset_value": "41.0",
                        "available_balance": "38.0",
                        "positions": [],
                        "transaction_time": 25_000
                    }]
                })
                .to_string(),
            )
        } else {
            (
                "200 OK".to_owned(),
                "".to_owned(),
                json!({"position": {"position": "0", "sign": 1}}).to_string(),
            )
        }
    })
    .await;
    let lt2 = LighterTrading::mock_multi_lane_test_client(&lt2_url, 1, 110, None, None);
    let breach_snap = LiveRefreshSnapshot {
        hl_equity_usd: 92.0,
        ..stale_snap
    };
    let breach_err = evaluate_synced_daily_loss_with_url(
        &handles,
        &lt2,
        &lt2_url,
        &handles.cfg,
        &breach_snap,
        &mut dl,
        100,
        25_000,
        LIGHTER_EQUITY_EMERGENCY_CONFIRM_NS * 3,
        &mut last_lt_rest_ns,
        44.0,
        Some(4.0),
        96.0,
    )
    .await;
    assert!(breach_err.is_err());
    assert_eq!(dl.brake_tier(), 4);

    hl_srv.abort();
    lt_srv.abort();
    lt2_srv.abort();
}

#[test]
fn live_tail_risk_wiring_escalates_margin_liq_and_synced_imbalance() {
    let cfg = EntropyLighterConfig::default();

    let normal = evaluate_live_tail_risk(
        &cfg,
        10_000,
        &hl_state("80.0", "10.0", "-0.2", Some("120.0")),
        80.0,
        60.0,
        Some(5.0),
        100.0,
        true,
    )
    .unwrap();
    assert_eq!(normal.action, TailRiskAction::Normal);
    assert!(apply_tail_risk_assessment(&normal).unwrap());

    // Margin util >= 0.70 triggers ReduceOnly without halting.
    let ro = evaluate_live_tail_risk(
        &cfg,
        10_000,
        &hl_state("100.0", "75.0", "-0.2", Some("120.0")),
        100.0,
        40.0,
        Some(5.0),
        100.0,
        false,
    )
    .unwrap();
    assert_eq!(ro.action, TailRiskAction::ReduceOnly);
    assert!(!apply_tail_risk_assessment(&ro).unwrap());

    // Crossed liquidation px -> 0.0 bps -> HaltAndFlatten error.
    let halt = evaluate_live_tail_risk(
        &cfg,
        10_000,
        &hl_state("100.0", "10.0", "0.2", Some("100.5")),
        100.0,
        40.0,
        Some(5.0),
        100.0,
        false,
    )
    .unwrap();
    assert_eq!(halt.action, TailRiskAction::HaltAndFlatten);
    assert!(apply_tail_risk_assessment(&halt).is_err());

    // Synced imbalance >= 0.75 (80 / 100 = 0.80) triggers ReduceOnly only when Lighter included.
    let imb = evaluate_live_tail_risk(
        &cfg,
        10_000,
        &hl_state("80.0", "10.0", "-0.2", Some("120.0")),
        80.0,
        20.0,
        Some(2.0),
        100.0,
        true,
    )
    .unwrap();
    assert_eq!(imb.action, TailRiskAction::ReduceOnly);
}

#[tokio::test]
async fn synced_imbalance_and_lighter_margin_latch_across_unsynced_ticks() {
    let breaker = RestWafCircuitBreaker::new();
    let handles = build_handles("http://127.0.0.1:9".to_owned(), breaker);
    let lt = LighterTrading::mock_multi_lane_test_client("http://127.0.0.1:9", 1, 110, None, None);
    let mut dl = DailyLossGuard::open(None, 0.0143, 140.0, 100).unwrap();
    let mut state = PeriodicRiskState {
        last_hl_eq: 100.0,
        last_lt_eq: 40.0,
        last_synced_hl_eq: 100.0,
        last_lt_margin_used: Some(4.0),
        last_lt_equity_rest_mono_ns: 0,
        synced_cross_venue_reduce_only: false,
        tail_risk_entry_ok: true,
    };
    let dummy_pos = PositionEvidence {
        account_index: 1,
        market_id: 110,
        position: Decimal::ZERO,
        transaction_time: Some(20_000),
        requested_at: Instant::now(),
        received_at: Instant::now(),
    };

    // 1. Synced tick with imbalance 110/(110+30) = 0.7857 >= 0.75 latches ReduceOnly.
    let imb_synced = LiveRefreshSnapshot {
        dex_state: hl_state("110.0", "10.0", "-0.2", Some("500.0")),
        hl_equity_usd: 110.0,
        lt_pos: dummy_pos,
        lt_equity_usd: 30.0,
        lt_equity_fresh: true,
        lt_margin_used_usd: Some(5.0),
    };
    evaluate_periodic_risk_with_url(
        &handles,
        &lt,
        "http://127.0.0.1:9",
        &handles.cfg,
        &imb_synced,
        &mut dl,
        100,
        20_000,
        100,
        100.0,
        &mut state,
    )
    .await
    .unwrap();
    assert!(state.synced_cross_venue_reduce_only);
    assert!(!state.tail_risk_entry_ok);

    // 2. Subsequent unsynced 3s tick preserves the ReduceOnly latch without flapping.
    let unsynced = LiveRefreshSnapshot {
        dex_state: hl_state("110.0", "10.0", "-0.2", Some("500.0")),
        hl_equity_usd: 110.0,
        lt_pos: dummy_pos,
        lt_equity_usd: 30.0,
        lt_equity_fresh: false,
        lt_margin_used_usd: None,
    };
    evaluate_periodic_risk_with_url(
        &handles,
        &lt,
        "http://127.0.0.1:9",
        &handles.cfg,
        &unsynced,
        &mut dl,
        100,
        23_000,
        200,
        100.0,
        &mut state,
    )
    .await
    .unwrap();
    assert!(state.synced_cross_venue_reduce_only);
    assert!(!state.tail_risk_entry_ok);

    // 3. Balanced synced tick clears the latch and restores entries.
    let balanced = LiveRefreshSnapshot {
        dex_state: hl_state("80.0", "10.0", "-0.2", Some("500.0")),
        hl_equity_usd: 80.0,
        lt_pos: dummy_pos,
        lt_equity_usd: 60.0,
        lt_equity_fresh: true,
        lt_margin_used_usd: Some(6.0),
    };
    evaluate_periodic_risk_with_url(
        &handles,
        &lt,
        "http://127.0.0.1:9",
        &handles.cfg,
        &balanced,
        &mut dl,
        100,
        26_000,
        300,
        100.0,
        &mut state,
    )
    .await
    .unwrap();
    assert!(!state.synced_cross_venue_reduce_only);
    assert!(state.tail_risk_entry_ok);

    // 4. High Lighter margin utilization (>= 0.70) also latches across unsynced ticks.
    let lt_high_margin = LiveRefreshSnapshot {
        dex_state: hl_state("80.0", "10.0", "-0.2", Some("500.0")),
        hl_equity_usd: 80.0,
        lt_pos: dummy_pos,
        lt_equity_usd: 60.0,
        lt_equity_fresh: true,
        lt_margin_used_usd: Some(45.0),
    };
    evaluate_periodic_risk_with_url(
        &handles,
        &lt,
        "http://127.0.0.1:9",
        &handles.cfg,
        &lt_high_margin,
        &mut dl,
        100,
        29_000,
        400,
        100.0,
        &mut state,
    )
    .await
    .unwrap();
    assert!(state.synced_cross_venue_reduce_only);
    assert!(!state.tail_risk_entry_ok);

    evaluate_periodic_risk_with_url(
        &handles,
        &lt,
        "http://127.0.0.1:9",
        &handles.cfg,
        &unsynced,
        &mut dl,
        100,
        32_000,
        500,
        100.0,
        &mut state,
    )
    .await
    .unwrap();
    assert!(state.synced_cross_venue_reduce_only);
    assert!(!state.tail_risk_entry_ok);
}

#[tokio::test]
async fn non_finite_margin_or_equity_fails_closed() {
    let breaker = RestWafCircuitBreaker::new();
    let handles = build_handles("http://127.0.0.1:9".to_owned(), breaker);
    let lt = LighterTrading::mock_multi_lane_test_client("http://127.0.0.1:9", 1, 7, None, None);
    let dummy_pos = PositionEvidence {
        account_index: 1,
        market_id: 0,
        position: Decimal::ZERO,
        transaction_time: Some(1_000),
        requested_at: Instant::now(),
        received_at: Instant::now(),
    };

    let mut dl = DailyLossGuard::open(None, 0.10, 140.0, 100).unwrap();
    let mut state = PeriodicRiskState {
        last_hl_eq: 80.0,
        last_lt_eq: 60.0,
        last_synced_hl_eq: 80.0,
        last_lt_margin_used: Some(4.0),
        last_lt_equity_rest_mono_ns: 0,
        synced_cross_venue_reduce_only: false,
        tail_risk_entry_ok: true,
    };

    let nan_margin = LiveRefreshSnapshot {
        dex_state: hl_state("80.0", "10.0", "0.0", Some("500.0")),
        hl_equity_usd: 80.0,
        lt_pos: dummy_pos,
        lt_equity_usd: 60.0,
        lt_equity_fresh: true,
        lt_margin_used_usd: Some(f64::NAN),
    };
    evaluate_periodic_risk_with_url(
        &handles,
        &lt,
        "http://127.0.0.1:9",
        &handles.cfg,
        &nan_margin,
        &mut dl,
        100,
        30_000,
        600,
        100.0,
        &mut state,
    )
    .await
    .unwrap();
    assert!(state.synced_cross_venue_reduce_only);
    assert!(!state.tail_risk_entry_ok);

    let nan_eq = LiveRefreshSnapshot {
        hl_equity_usd: f64::NAN,
        lt_equity_usd: 60.0,
        lt_equity_fresh: true,
        ..nan_margin
    };
    assert!(
        evaluate_synced_daily_loss_with_url(
            &handles,
            &lt,
            "http://127.0.0.1:9",
            &handles.cfg,
            &nan_eq,
            &mut dl,
            100,
            31_000,
            700,
            &mut 0,
            60.0,
            None,
            80.0,
        )
        .await
        .is_err()
    );
}

#[test]
fn sequential_order_budget_is_halted_tracks_rate_limit_halt_and_typestate_gate() {
    use crate::runtime::live_dispatch::{TypestateDraftParams, build_and_reserve_intent};
    use crate::strategy::sequential_basis::{SequentialLeg, SequentialOrderBudget};
    use aleph_domain::{
        Bps, LatencyTrace, PriceTicks, SizeLots, VenueId, VenueMarketId, VirtualClock,
    };
    use aleph_exec::{
        ExecutionIntentKind, ExposureReservationLedger, OmsSide, OmsTimeInForce,
        PreTradeRiskPipeline, RiskBlockReason,
    };

    let mut cfg = EntropyLighterConfig::default();
    cfg.lighter_budget.shared_quota_dir = None;
    cfg.lighter_budget.max_consecutive_rate_limits_before_halt = 2;
    let mut budget = SequentialOrderBudget::new(&cfg).unwrap();
    assert!(!budget.is_any_halted());
    assert!(!budget.record_rate_limit(SequentialLeg::Lighter, 1_000, None));
    assert!(!budget.is_any_halted());
    assert!(budget.record_rate_limit(SequentialLeg::Lighter, 2_000, None));
    assert!(budget.is_any_halted());

    let clk = VirtualClock::new(1_700_000_000_000);
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(100)));
    let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
    let blocked = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: "seq-rl-entry".into(),
            venue_id: VenueId::LIGHTER_CORE,
            market_id: VenueMarketId(110),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: false,
            price_ticks: PriceTicks::new(10_000),
            lots: SizeLots::new(10),
            tick_size: Decimal::new(1, 2),
            lot_size: Decimal::new(1, 2),
            slippage_bps: Bps::ZERO,
            intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
            projected_exposure_usd: 100.0,
            daily_loss_breached: false,
            dms_valid: true,
            rate_budget_allowed: !budget.is_any_halted(),
            trace: LatencyTrace::new(),
        },
        &mut risk,
        &ledger,
        &clk,
    );
    assert!(matches!(
        blocked,
        Err((_, RiskBlockReason::RateBudgetBlocked))
    ));

    let exit_ok = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: "seq-rl-exit".into(),
            venue_id: VenueId::LIGHTER_CORE,
            market_id: VenueMarketId(110),
            side: OmsSide::Sell,
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: true,
            price_ticks: PriceTicks::new(10_000),
            lots: SizeLots::new(10),
            tick_size: Decimal::new(1, 2),
            lot_size: Decimal::new(1, 2),
            slippage_bps: Bps::ZERO,
            intent_kind: ExecutionIntentKind::ReduceOnlyExit,
            projected_exposure_usd: 100.0,
            daily_loss_breached: false,
            dms_valid: true,
            rate_budget_allowed: !budget.is_any_halted(),
            trace: LatencyTrace::new(),
        },
        &mut risk,
        &ledger,
        &clk,
    )
    .expect("reduce-only exit bypasses rate-budget block");
    exit_ok.abort("test");
}
