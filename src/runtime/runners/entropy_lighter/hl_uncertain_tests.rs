//! Unit tests for `LBUG-035` (HL `/info` uncertain reconciliation) and `LBUG-036`
//! (`expiresAfter` non-execution proof, shutdown poll window, and OMS terminal sync).

use super::hl_uncertain::reconcile_hl_uncertain_submit_with_step;
use super::live_exec::{LiveExecCtx, LiveLegOrder};
use super::owned_positions::OwnedPositions;
use super::reconcile::{
    LegDispatchError, TrackedOrderMeta, TrackedReservation, settle_dispatched_leg_outcome,
    settle_shutdown_reservations_from_evidence_with_px,
};
use super::reconcile_watermark::{RefreshDecision, VenuePositionWatermarkGuard};
use super::shutdown::{LiveLoopExit, finalize_live_shutdown};
use super::venues::{L1IsolationCheck, LighterMarketDetail, LiveHandles};
use crate::exchanges::hyperliquid::{
    HyperliquidInfo, HyperliquidTrading, Network as HlNetwork, OpenOrder, OrderLookup,
    PerpAsset as HlPerpAsset, PerpMarket as HlPerpMarket, PerpOrder, TimeInForce as HlTif,
};
use crate::exchanges::lighter::trading::{
    LighterCredentials, LighterDomain, LighterTrading, OrderDetail,
};
use crate::execution::PreTradeRiskPipeline;
use crate::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
use crate::execution::types::JournalNs;
use crate::order_tracker::OrderTracker;
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent,
};
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp, LiveVenueGateway};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialBasisEngine, SequentialLeg, SequentialLegConstraints,
};
use crate::transport::http_rest::RestOutcome;
use aleph_domain::{
    Bps, Clock, LatencyTrace, PriceTicks, SizeLots, SystemClock, VenueId, VenueMarketId,
};
use aleph_exec::{
    DispatchedOrder, ExecutionIntentKind, ExposureReservationLedger, GatewayError,
    OmsCreateRequest, OmsSide, OmsTimeInForce, ReconcileSnapshot,
};
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

struct DummyGateway;

#[async_trait]
impl LiveGatewayBackend for DummyGateway {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        RestOutcome::Rejected {
            status: 501,
            message: "test".to_owned(),
        }
    }

    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> std::result::Result<ReconcileSnapshot, GatewayError> {
        let now_ns = SystemClock.now_unix_ns();
        Ok(ReconcileSnapshot {
            venue_id: VenueId::ENTROPY,
            market_id,
            observed_unix_ns: now_ns,
            open_orders: Vec::new(),
            fill_watermark_unix_ns: now_ns,
        })
    }
}

async fn spawn_mock_json(
    handler: impl Fn(&str, &str) -> (u16, &'static str, String) + Send + Sync + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let h = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                continue;
            }
            let mut content_len = 0usize;
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).await.unwrap();
                if hdr.trim().is_empty() {
                    break;
                }
                if let Some(val) = hdr.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = val.trim().parse().unwrap_or(0);
                }
            }
            let mut body_buf = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut body_buf).await.unwrap();
            }
            let ep = req_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .split('?')
                .next()
                .unwrap_or("/");
            let (status, reason, body) = h(ep, &String::from_utf8_lossy(&body_buf));
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            let _ = reader.get_mut().shutdown().await;
        }
    });
    (url, task)
}

fn hl_state(coin: &str, szi: Option<&str>, time_ms: u64) -> String {
    let asset_positions = match szi {
        Some(pos) => vec![json!({
            "position": {"coin": coin, "szi": pos, "unrealizedPnl": "0"}
        })],
        None => Vec::new(),
    };
    json!({
        "marginSummary": {"accountValue": "1000", "totalNtlPos": "0", "totalMarginUsed": "0"},
        "assetPositions": asset_positions,
        "withdrawable": "1000",
        "time": time_ms
    })
    .to_string()
}

fn test_handles(hl_url: String) -> (LiveHandles, EntropyLighterConfig, HlPerpMarket) {
    let mut cfg = EntropyLighterConfig::default();
    cfg.shm_book_feed.enabled = false;
    let hl_info = HyperliquidInfo::new(HlNetwork::Testnet)
        .unwrap()
        .with_test_url(hl_url);
    let hl_trading = HyperliquidTrading::unsigned_for_test(hl_info.clone());
    let hl_market = HlPerpMarket {
        asset_id: 100_000,
        asset: HlPerpAsset {
            name: cfg.hl_coin.clone(),
            sz_decimals: 4,
            max_leverage: 10,
            is_delisted: false,
            growth_mode: None,
            deployer_fee_scale: None,
        },
        collateral_token: None,
        mark_price: d("100"),
        oracle_price: d("100"),
        hourly_funding: Decimal::ZERO,
        open_interest: d("1000"),
    };
    let priv_hex = "11".repeat(40);
    let creds = LighterCredentials::from_env(|k| match k {
        "LIGHTER_ACCOUNT_INDEX" => Some("1".to_owned()),
        "LIGHTER_PRIVATE_KEY" => Some(priv_hex.clone()),
        "LIGHTER_API_KEY_INDEX" => Some("7".to_owned()),
        "LIGHTER_CHAIN_ID" => Some("300".to_owned()),
        _ => None,
    })
    .unwrap();
    let handles = LiveHandles {
        cfg: cfg.clone(),
        hl_account: "0x1111111111111111111111111111111111111111".to_owned(),
        hl_user_abstraction: None,
        hl_initial_time_ms: 0,
        hl_info,
        hl_trading,
        hl_market: hl_market.clone(),
        lighter_domain: LighterDomain::CoreTestnet,
        lighter_detail: LighterMarketDetail {
            market_id: 0,
            symbol: "ETH".to_owned(),
            market_type: "perp".to_owned(),
            status: "active".to_owned(),
            size_decimals: 4,
            price_decimals: 2,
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
        hl_equity_usd: 1_000.0,
        lighter_equity_usd: 1_000.0,
        lighter_margin_used_usd: None,
        lighter_account_type: Some(0),
        lighter_transaction_time: 10_000,
        shm_verified: false,
        flat_start_verified: true,
        ws: super::ws_state::EntropyLighterWsBundle::disabled(),
    };
    (handles, cfg, hl_market)
}

struct TestHarness {
    handles: LiveHandles,
    cfg: EntropyLighterConfig,
    hl_market: HlPerpMarket,
    lt_trading: LighterTrading,
    journal: ExecutionJournal,
    jpath: PathBuf,
    engine: SequentialBasisEngine,
    gateway: LiveVenueGateway<SystemClock>,
    ledger: Arc<ExposureReservationLedger>,
    active: HashMap<String, TrackedReservation>,
    wm_guard: VenuePositionWatermarkGuard,
    clock: SystemClock,
}

impl TestHarness {
    fn new(tag: &str, hl_url: String, lt_url: &str) -> Self {
        let (handles, cfg, hl_market) = test_handles(hl_url);
        let mut lt_trading = LighterTrading::mock_multi_lane_test_client(lt_url, 1, 7, None, None);
        lt_trading.test_auth_token = Some("fixture-read-auth");
        let jpath = std::env::temp_dir().join(format!("{tag}_{}.jsonl", uuid::Uuid::new_v4()));
        let journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let clock = SystemClock;
        let engine = SequentialBasisEngine::new(
            cfg.clone(),
            SequentialLegConstraints::default(),
            120_002,
            1,
        )
        .unwrap();
        let gateway =
            LiveVenueGateway::http_only(VenueId::ENTROPY, clock, Arc::new(DummyGateway)).unwrap();
        Self {
            handles,
            cfg,
            hl_market,
            lt_trading,
            journal,
            jpath,
            engine,
            gateway,
            ledger: Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000))),
            active: HashMap::new(),
            wm_guard: VenuePositionWatermarkGuard::seeded(10_000, 10_000),
            clock,
        }
    }

    fn ctx(&mut self, owned: OwnedPositions) -> LiveExecCtx<'_> {
        LiveExecCtx {
            handles: &self.handles,
            owned,
            lighter_trading: &self.lt_trading,
            journal: &mut self.journal,
            engine: &mut self.engine,
            gateway: &self.gateway,
            exposure_ledger: &self.ledger,
            active_reservations: &mut self.active,
            watermark_guard: &mut self.wm_guard,
            started_mono_ns: self.clock.now_monotonic_ns().0,
            clock: &self.clock,
        }
    }

    fn dispatch_sell_exit(&mut self, cloid: &str) -> DispatchedOrder {
        let rel_clock = RelativeMonotonicClock::new(&self.clock, self.clock.now_monotonic_ns().0);
        let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
        let res = build_and_reserve_intent(
            TypestateDraftParams {
                client_id: cloid.to_owned(),
                venue_id: VenueId::ENTROPY,
                market_id: VenueMarketId(120_002),
                side: OmsSide::Sell,
                time_in_force: OmsTimeInForce::Ioc,
                reduce_only: true,
                price_ticks: PriceTicks::new(13_000),
                lots: SizeLots::new(20),
                tick_size: d("0.01"),
                lot_size: d("0.01"),
                slippage_bps: Bps::ZERO,
                intent_kind: ExecutionIntentKind::ReduceOnlyExit,
                projected_exposure_usd: 20.0,
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                trace: LatencyTrace::new(),
            },
            &mut risk,
            &self.ledger,
            &rel_clock,
        )
        .unwrap();
        res.journal_with_kind(
            &mut self.journal,
            "entropy",
            JournalNs(1_000_000_000),
            Some("reduce_only_ioc"),
        )
        .unwrap()
        .into_dispatched(rel_clock.now_monotonic_ns())
    }

    async fn run_reconcile(
        &mut self,
        cloid: &str,
        err_msg: &str,
        exp: Option<u64>,
        max_attempts: usize,
    ) -> std::result::Result<(Decimal, Decimal, Option<String>, String), LegDispatchError> {
        let req = sample_leg_req(cloid);
        let order = sample_hl_order(cloid);
        let mut ctx = self.ctx(OwnedPositions::default());
        reconcile_hl_uncertain_submit_with_step(
            &mut ctx,
            &req,
            &order,
            d("0.15"),
            anyhow::anyhow!("{err_msg}"),
            exp,
            Duration::from_millis(5),
            max_attempts,
        )
        .await
    }
}

fn sample_hl_order(cloid: &str) -> PerpOrder {
    PerpOrder {
        is_buy: false,
        size: d("0.15"),
        limit_price: d("130.00"),
        reduce_only: true,
        time_in_force: HlTif::Ioc,
        client_order_id: Some(cloid.to_owned()),
    }
}

fn sample_leg_req(cloid: &str) -> LiveLegOrder<'_> {
    LiveLegOrder {
        leg: SequentialLeg::Entropy,
        client_id: cloid,
        is_buy: false,
        qty: d("0.15"),
        limit_price: d("130.00"),
        ref_px: d("130.00"),
        reduce_only: true,
        intent_kind: ExecutionIntentKind::ReduceOnlyExit,
        time_in_force: OmsTimeInForce::Ioc,
        now_ms: 10_000,
        daily_loss_breached: false,
    }
}

#[tokio::test]
async fn lbug035b_reconcile_recovers_expired_unadmitted_ioc_without_crash() {
    let hl_coin = EntropyLighterConfig::default().hl_coin;
    let info_calls = Arc::new(AtomicUsize::new(0));
    let ic = Arc::clone(&info_calls);
    let (hl_url, hl_srv) = spawn_mock_json(move |ep, body| {
        assert_eq!(ep, "/info");
        ic.fetch_add(1, Ordering::Relaxed);
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        match v["type"].as_str().unwrap_or("") {
            "orderStatus" => (200, "OK", json!({"status": "unknownOid"}).to_string()),
            "openOrders" | "frontendOpenOrders" => (200, "OK", "[]".to_owned()),
            "clearinghouseState" => (200, "OK", hl_state(&hl_coin, Some("0.15"), 16_600)),
            other => panic!("unexpected HL /info query: {other}"),
        }
    })
    .await;

    let mut h = TestHarness::new("lbug035b_exp", hl_url, "http://127.0.0.1:9");
    h.engine
        .reconcile_positions(d("0.15"), d("-0.15"), 10_000, 10_000, 10_000);
    let cloid = crate::execution::types::HyperliquidCloid::format(1, 35).to_string();
    let res = h
        .run_reconcile(&cloid, "remote close: Inactive", Some(15_000), 4)
        .await
        .unwrap();
    hl_srv.abort();
    assert_eq!(
        res,
        (
            Decimal::ZERO,
            Decimal::ZERO,
            None,
            "reconciled_expired_unadmitted".to_owned()
        )
    );
    assert_eq!(
        h.wm_guard
            .accept_refresh_with_positions(16_599, Some(d("0.15")), Some(10_000), false),
        RefreshDecision::RejectStaleEntropy {
            snapshot_ms: 16_599,
            watermark_ms: 16_600
        }
    );
    assert!(info_calls.load(Ordering::Relaxed) >= 3);
    let raw = std::fs::read_to_string(&h.jpath).unwrap();
    let _ = std::fs::remove_file(&h.jpath);
    assert!(raw.contains("reconciled_expired_unadmitted"));
}

#[tokio::test]
async fn lbug035b_reconcile_recovers_filled_order_after_ws_disconnect() {
    let hl_coin = EntropyLighterConfig::default().hl_coin;
    let cloid = crate::execution::types::HyperliquidCloid::format(1, 36).to_string();
    let cloid_srv = cloid.clone();
    let (hl_url, hl_srv) = spawn_mock_json(move |ep, body| {
        assert_eq!(ep, "/info");
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        match v["type"].as_str().unwrap_or("") {
            "orderStatus" => (
                200,
                "OK",
                json!({
                    "status": "order",
                    "order": {
                        "order": {
                            "coin": hl_coin, "side": "A", "limitPx": "130.00", "sz": "0.00",
                            "oid": 774411, "timestamp": 10_000, "cloid": cloid_srv, "origSz": "0.15"
                        },
                        "status": "filled",
                        "statusTimestamp": 10_200
                    }
                })
                .to_string(),
            ),
            "openOrders" | "frontendOpenOrders" => (200, "OK", "[]".to_owned()),
            "clearinghouseState" => (200, "OK", hl_state(&hl_coin, Some("0"), 10_300)),
            other => panic!("unexpected HL /info query: {other}"),
        }
    })
    .await;

    let mut h = TestHarness::new("lbug035b_fill", hl_url, "http://127.0.0.1:9");
    let res = h
        .run_reconcile(&cloid, "remote close: Inactive", Some(15_000), 4)
        .await
        .unwrap();
    hl_srv.abort();
    assert_eq!(
        res,
        (
            d("0.15"),
            Decimal::ZERO,
            Some("774411".to_owned()),
            "reconciled_uncertain_terminal".to_owned()
        )
    );
    assert_eq!(
        h.wm_guard
            .accept_refresh_with_positions(10_299, Some(d("0")), Some(10_000), false),
        RefreshDecision::RejectStaleEntropy {
            snapshot_ms: 10_299,
            watermark_ms: 10_300
        }
    );
    let _ = std::fs::remove_file(&h.jpath);
}

#[tokio::test]
async fn lbug035b_reconcile_fails_closed_before_expiry_pos_change_or_rate_limit() {
    let hl_coin = EntropyLighterConfig::default().hl_coin;
    let changed_pos = Arc::new(AtomicBool::new(false));
    let cp = Arc::clone(&changed_pos);
    let state_time = Arc::new(AtomicUsize::new(15_500));
    let st = Arc::clone(&state_time);
    let info_calls = Arc::new(AtomicUsize::new(0));
    let ic = Arc::clone(&info_calls);

    let (hl_url, hl_srv) = spawn_mock_json(move |ep, body| {
        assert_eq!(ep, "/info");
        ic.fetch_add(1, Ordering::Relaxed);
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        match v["type"].as_str().unwrap_or("") {
            "orderStatus" => (200, "OK", json!({"status": "unknownOid"}).to_string()),
            "openOrders" | "frontendOpenOrders" => (200, "OK", "[]".to_owned()),
            "clearinghouseState" => {
                let szi = if cp.load(Ordering::Acquire) {
                    "0"
                } else {
                    "0.15"
                };
                (
                    200,
                    "OK",
                    hl_state(&hl_coin, Some(szi), st.load(Ordering::Acquire) as u64),
                )
            }
            other => panic!("unexpected HL /info query: {other}"),
        }
    })
    .await;

    let mut h = TestHarness::new("lbug035b_neg", hl_url, "http://127.0.0.1:9");
    let cloid = crate::execution::types::HyperliquidCloid::format(1, 37).to_string();

    let err_rl = h
        .run_reconcile(&cloid, "429 Too Many Requests", Some(15_000), 2)
        .await
        .unwrap_err();
    assert!(matches!(err_rl, LegDispatchError::Uncertain { .. }));
    assert_eq!(info_calls.load(Ordering::Relaxed), 0);

    let err_early = h
        .run_reconcile(&cloid, "remote close: Inactive", Some(15_000), 2)
        .await
        .unwrap_err();
    assert!(matches!(err_early, LegDispatchError::Uncertain { .. }));

    state_time.store(16_600, Ordering::Release);
    changed_pos.store(true, Ordering::Release);
    let err_pos = h
        .run_reconcile(&cloid, "remote close: Inactive", Some(15_000), 2)
        .await
        .unwrap_err();
    assert!(matches!(err_pos, LegDispatchError::Uncertain { .. }));
    hl_srv.abort();
    let _ = std::fs::remove_file(&h.jpath);
}

#[tokio::test]
async fn lbug036_shutdown_waits_past_expiry_clears_reservation_and_oms_and_flattens() {
    let hl_coin = EntropyLighterConfig::default().hl_coin;
    let cloid = crate::execution::types::HyperliquidCloid::format(1, 38).to_string();
    let hl_pos_open = Arc::new(AtomicBool::new(true));
    let status_polls = Arc::new(AtomicUsize::new(0));
    let hpo = Arc::clone(&hl_pos_open);
    let sp = Arc::clone(&status_polls);

    let (hl_url, hl_srv) = spawn_mock_json(move |ep, body| match ep {
        "/info" => {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            match v["type"].as_str().unwrap_or("") {
                "openOrders" | "frontendOpenOrders" => (200, "OK", "[]".to_owned()),
                "orderStatus" => {
                    sp.fetch_add(1, Ordering::Relaxed);
                    (200, "OK", json!({"status": "unknownOid"}).to_string())
                }
                "clearinghouseState" => {
                    let open = hpo.load(Ordering::Acquire);
                    let t = if !open {
                        16_700
                    } else if sp.load(Ordering::Acquire) < 2 {
                        15_500
                    } else {
                        16_600
                    };
                    let szi = if open { "0.2" } else { "0" };
                    (200, "OK", hl_state(&hl_coin, Some(szi), t))
                }
                "l2Book" => (
                    200,
                    "OK",
                    json!({
                        "coin": hl_coin,
                        "time": 16_700,
                        "levels": [
                            [{"px": "130.0", "sz": "5.0", "n": 1}],
                            [{"px": "130.1", "sz": "5.0", "n": 1}]
                        ]
                    })
                    .to_string(),
                ),
                other => panic!("unexpected HL /info query: {other}"),
            }
        }
        "/exchange" => {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            if v["action"]["type"].as_str() == Some("order") {
                hpo.store(false, Ordering::Release);
                (
                    200,
                    "OK",
                    json!({
                        "status": "ok",
                        "response": {
                            "type": "order",
                            "data": {"statuses": [{"filled": {"totalSz": "0.2", "avgPx": "130.0", "oid": 9955}}]}
                        }
                    })
                    .to_string(),
                )
            } else if v["action"]["type"].as_str() == Some("cancelByCloid") {
                (
                    200,
                    "OK",
                    json!({"status": "ok", "response": {"type": "cancel", "data": {"statuses": ["success"]}}})
                        .to_string(),
                )
            } else {
                (200, "OK", json!({"status": "ok", "response": {"type": "default"}}).to_string())
            }
        }
        other => panic!("unexpected HL endpoint: {other}"),
    })
    .await;

    let (lt_url, lt_srv) = spawn_mock_json(move |ep, _| match ep {
        "/api/v1/sendTx" | "/api/v1/sendTxBatch" => (
            200,
            "OK",
            json!({"code": 200, "tx_hash": "0xflat"}).to_string(),
        ),
        "/api/v1/accountActiveOrders" => {
            (200, "OK", json!({"code": 200, "orders": []}).to_string())
        }
        "/api/v1/accountOrders" => (200, "OK", json!({"code": 200, "orders": []}).to_string()),
        "/api/v1/account" => (
            200,
            "OK",
            json!({
                "code": 200,
                "accounts": [{"index": 1, "transaction_time": 16_600, "positions": []}]
            })
            .to_string(),
        ),
        "/api/v1/orderBookOrders" => (
            200,
            "OK",
            json!({
                "code": 200,
                "bids": [{"price": "130.0", "remaining_base_amount": "5.0"}],
                "asks": [{"price": "130.1", "remaining_base_amount": "5.0"}]
            })
            .to_string(),
        ),
        other => panic!("unexpected LT endpoint: {other}"),
    })
    .await;

    let mut h = TestHarness::new("lbug036_sd", hl_url, &lt_url);
    h.wm_guard = VenuePositionWatermarkGuard::default().with_entropy_lot_size(d("0.01"));
    let disp = h.dispatch_sell_exit(&cloid);
    let _ = settle_dispatched_leg_outcome::<()>(
        disp,
        Err(LegDispatchError::Uncertain {
            err: anyhow::anyhow!("remote close: Inactive"),
            meta: Box::new(TrackedOrderMeta {
                leg: SequentialLeg::Entropy,
                client_id: cloid.clone(),
                is_buy: false,
                qty: d("0.2"),
                limit_price: d("130.00"),
                sent_at_ms: 10_000,
                before_pos: d("0.2"),
                hl_oid: None,
                lighter_coi: None,
                expires_after_ms: Some(15_000),
            }),
        }),
        &mut h.active,
    );
    h.engine
        .reconcile_positions(d("0.2"), Decimal::ZERO, 10_000, 10_000, 10_000);
    h.engine
        .oms_mut()
        .submit_create(OmsCreateRequest {
            client_id: cloid.clone(),
            venue_id: VenueId::ENTROPY,
            market_id: VenueMarketId(120_002),
            side: OmsSide::Sell,
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: true,
            price: d("130.00"),
            qty: d("0.2"),
            trace: LatencyTrace::new(),
        })
        .unwrap();
    assert_eq!(h.engine.oms().active_order_count(), 1);

    let mut owned = OwnedPositions::default();
    owned.record(SequentialLeg::Entropy, true, d("0.2"));
    let cfg_clone = h.cfg.clone();
    let market_clone = h.hl_market.clone();
    let mut shm_feed = None;
    {
        let mut ctx = h.ctx(owned);
        finalize_live_shutdown(
            &mut shm_feed,
            &mut ctx,
            &cfg_clone,
            None,
            &market_clone,
            1,
            LiveLoopExit::SignalShutdown,
        )
        .await
        .unwrap();
    }
    hl_srv.abort();
    lt_srv.abort();

    assert!(
        h.active.is_empty(),
        "uncertain HL reservation should clear after expiry proof"
    );
    assert_eq!(
        h.engine.oms().active_order_count(),
        0,
        "OMS order must clear alongside reservation"
    );
    let raw = std::fs::read_to_string(&h.jpath).unwrap();
    let _ = std::fs::remove_file(&h.jpath);
    let records: Vec<ExecutionJournalRecord> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(records.iter().any(|r| matches!(r, ExecutionJournalRecord::IntentTerminal { status, .. } if status == "shutdown_reconciled:expired_unadmitted")));
    assert!(
        matches!(
            records.last(),
            Some(ExecutionJournalRecord::CleanShutdown { .. })
        ),
        "records={records:?}"
    );
}

#[test]
fn lbug036_settle_shutdown_fails_closed_if_hl_oid_some_or_expiry_none() {
    let hl_coin = "xyz:NVDA";
    let lt_open: [OrderDetail; 0] = [];
    for (hl_oid, expires_after_ms) in [(Some(8801), Some(15_000)), (None, None)] {
        let mut h = TestHarness::new(
            "lbug036_fc",
            "http://127.0.0.1:9".into(),
            "http://127.0.0.1:9",
        );
        let cloid = crate::execution::types::HyperliquidCloid::format(1, 39).to_string();
        let disp = h.dispatch_sell_exit(&cloid);
        h.active.insert(
            cloid.clone(),
            TrackedReservation {
                dispatched: disp,
                meta: TrackedOrderMeta {
                    leg: SequentialLeg::Entropy,
                    client_id: cloid.clone(),
                    is_buy: false,
                    qty: d("0.15"),
                    limit_price: d("130.00"),
                    sent_at_ms: 10_000,
                    before_pos: d("0.15"),
                    hl_oid,
                    lighter_coi: None,
                    expires_after_ms,
                },
            },
        );
        let mut lookups = HashMap::new();
        lookups.insert(cloid.clone(), OrderLookup::Unknown);
        let dex_state: crate::exchanges::hyperliquid::AccountState =
            serde_json::from_str(&hl_state(hl_coin, Some("0.15"), 20_000)).unwrap();
        let open_orders: [OpenOrder; 0] = [];
        let settled = settle_shutdown_reservations_from_evidence_with_px(
            &mut h.active,
            hl_coin,
            Some(&open_orders),
            Some(&dex_state),
            &lookups,
            Some(&lt_open),
            None,
            Some(&[]),
            |_, _, _, _| Ok(()),
        );
        assert!(settled.is_empty());
        assert_eq!(h.active.len(), 1);
        let _ = h.active.remove(&cloid).unwrap().dispatched.disarm_guard();
        let _ = std::fs::remove_file(&h.jpath);
    }
}

mod cancel_receipts;
