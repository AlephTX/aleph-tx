use super::live_exec::LiveExecCtx;
use super::reconcile::{LegDispatchError, TrackedOrderMeta, settle_dispatched_leg_outcome};
use super::reconcile_watermark::{RefreshDecision, VenuePositionWatermarkGuard};
use super::shutdown::{LiveLoopExit, finalize_live_shutdown};
use super::venues::{L1IsolationCheck, LighterMarketDetail, LiveHandles};
use crate::exchanges::hyperliquid::{
    HyperliquidInfo, HyperliquidTrading, Network as HlNetwork, PerpAsset as HlPerpAsset,
    PerpMarket as HlPerpMarket,
};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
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
    ExecutionIntentKind, ExposureReservationLedger, GatewayError, OmsSide, OmsTimeInForce,
    ReconcileSnapshot,
};
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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
    let cfg = EntropyLighterConfig::default();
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

#[test]
fn watermark_guard_rejects_zero_snapshot_against_minimum_lot_position() {
    for mut guard in [
        VenuePositionWatermarkGuard::seeded(50_000, 10_000),
        VenuePositionWatermarkGuard::seeded(50_000, 10_000).with_entropy_lot_size(d("0.0001")),
    ] {
        guard.record_unverified_entropy_fill_at_venue_clock(d("0.0001"));
        assert!(matches!(
            guard.accept_refresh_with_positions(50_100, Some(Decimal::ZERO), Some(10_100), false),
            RefreshDecision::RejectUnverifiedEntropyFill { .. }
        ));
        assert_eq!(
            guard.accept_refresh_with_positions(50_200, Some(d("0.0001")), Some(10_200), false),
            RefreshDecision::Accept {
                entropy_ms: 50_200,
                lighter_tx_time: 10_200,
            }
        );
    }
}

#[tokio::test]
async fn shutdown_flattens_newly_discovered_naked_position_after_settlement_and_respects_failure() {
    for book_fail in [false, true] {
        let cloid = crate::execution::types::HyperliquidCloid::format(1, 7).to_string();
        let hl_pos_state = Arc::new(AtomicUsize::new(1)); // 1 => +0.4 discovered; 0 => flattened 0
        let actions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let order_sizes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ps = Arc::clone(&hl_pos_state);
        let act_log = Arc::clone(&actions);
        let sz_log = Arc::clone(&order_sizes);
        let cloid_srv = cloid.clone();
        let hl_coin = EntropyLighterConfig::default().hl_coin;

        let (hl_url, hl_srv) = spawn_mock_json(move |ep, body| match ep {
            "/info" => {
                let v: serde_json::Value = serde_json::from_str(body).unwrap();
                match v["type"].as_str().unwrap_or("") {
                    "openOrders" | "frontendOpenOrders" => (200, "OK", "[]".to_owned()),
                    "orderStatus" => (
                        200,
                        "OK",
                        json!({
                            "status": "order",
                            "order": {
                                "order": {
                                    "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "0.6",
                                    "oid": 8801, "timestamp": 10_000, "cloid": cloid_srv, "origSz": "1.0"
                                },
                                "status": "canceled",
                                "statusTimestamp": 10_100
                            }
                        })
                        .to_string(),
                    ),
                    "clearinghouseState" => {
                        let szi = if ps.load(Ordering::Acquire) > 0 {
                            Some("0.4")
                        } else {
                            Some("0")
                        };
                        (200, "OK", hl_state(&hl_coin, szi, 10_200))
                    }
                    "l2Book" => {
                        if book_fail {
                            (500, "Internal Server Error", "{}".to_owned())
                        } else {
                            (
                                200,
                                "OK",
                                json!({
                                    "coin": hl_coin,
                                    "time": 10_300,
                                    "levels": [
                                        [{"px": "100.0", "sz": "5.0", "n": 1}],
                                        [{"px": "100.1", "sz": "5.0", "n": 1}]
                                    ]
                                })
                                .to_string(),
                            )
                        }
                    }
                    other => panic!("unexpected HL /info query: {other}"),
                }
            }
            "/exchange" => {
                let v: serde_json::Value = serde_json::from_str(body).unwrap();
                let at = v["action"]["type"].as_str().unwrap_or("unknown").to_owned();
                act_log.lock().unwrap().push(at.clone());
                if at == "order" {
                    let ord_sz = v["action"]["orders"][0]["s"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    sz_log.lock().unwrap().push(ord_sz);
                    ps.store(0, Ordering::Release);
                    (
                        200,
                        "OK",
                        json!({
                            "status": "ok",
                            "response": {
                                "type": "order",
                                "data": {
                                    "statuses": [{"filled": {"totalSz": "0.4", "avgPx": "100.0", "oid": 9902}}]
                                }
                            }
                        })
                        .to_string(),
                    )
                } else if at == "cancelByCloid" {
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
        let (lt_url, lt_srv) = spawn_mock_json(|ep, _| match ep {
            "/api/v1/sendTx" | "/api/v1/sendTxBatch" => (
                200,
                "OK",
                json!({"code": 200, "tx_hash": "0xcancel"}).to_string(),
            ),
            "/api/v1/accountActiveOrders" => {
                (200, "OK", json!({"code": 200, "orders": []}).to_string())
            }
            "/api/v1/account" => (
                200,
                "OK",
                json!({
                    "code": 200,
                    "accounts": [{"index": 1, "positions": [], "transaction_time": 10_200}]
                })
                .to_string(),
            ),
            "/api/v1/orderBookOrders" => (
                200,
                "OK",
                json!({
                    "code": 200,
                    "bids": [{"price": "100.0", "remaining_base_amount": "5.0"}],
                    "asks": [{"price": "100.1", "remaining_base_amount": "5.0"}]
                })
                .to_string(),
            ),
            other => panic!("unexpected LT endpoint: {other}"),
        })
        .await;

        let (handles, mut cfg, hl_market) = test_handles(hl_url);
        cfg.shm_book_feed.enabled = false;
        let mut lt_trading = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
        lt_trading.test_auth_token = Some("fixture-read-auth");
        let sys_clock = SystemClock;
        let rel_clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
        let jpath = std::env::temp_dir().join(format!(
            "shutdown_post_flat_{book_fail}_{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
        let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
        let res = build_and_reserve_intent(
            TypestateDraftParams {
                client_id: cloid.clone(),
                venue_id: VenueId::ENTROPY,
                market_id: VenueMarketId(100_000),
                side: OmsSide::Buy,
                time_in_force: OmsTimeInForce::Alo,
                reduce_only: false,
                price_ticks: PriceTicks::new(10_000),
                lots: SizeLots::new(10),
                tick_size: d("0.01"),
                lot_size: d("0.1"),
                slippage_bps: Bps::ZERO,
                intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                projected_exposure_usd: 100.0,
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                trace: LatencyTrace::new(),
            },
            &mut risk,
            &ledger,
            &rel_clock,
        )
        .unwrap();
        let disp = res
            .journal_with_kind(
                &mut journal,
                "entropy",
                JournalNs(1_000_000_000),
                Some("alo"),
            )
            .unwrap()
            .into_dispatched(rel_clock.now_monotonic_ns());
        let mut active_reservations = HashMap::new();
        let _ = settle_dispatched_leg_outcome::<()>(
            disp,
            Err(LegDispatchError::Uncertain {
                err: anyhow::anyhow!("lost HL ack"),
                meta: Box::new(TrackedOrderMeta {
                    leg: SequentialLeg::Entropy,
                    client_id: cloid.clone(),
                    is_buy: true,
                    qty: d("1.0"),
                    limit_price: d("100.0"),
                    sent_at_ms: 10_000,
                    before_pos: Decimal::ZERO,
                    hl_oid: Some(8801),
                    lighter_coi: None,
                    expires_after_ms: None,
                }),
            }),
            &mut active_reservations,
        );
        // Engine local inv_entropy starts at 0!
        let mut engine = SequentialBasisEngine::new(
            cfg.clone(),
            SequentialLegConstraints::default(),
            120_002,
            1,
        )
        .unwrap();
        assert_eq!(engine.inv_entropy(), Decimal::ZERO);
        let gateway =
            LiveVenueGateway::http_only(VenueId::ENTROPY, sys_clock, Arc::new(DummyGateway))
                .unwrap();
        let mut wm_guard = VenuePositionWatermarkGuard::default()
            .with_entropy_lot_size(handles.constraints.entropy_step_size());
        let mut shm_feed = None;
        let mut ctx = LiveExecCtx {
            owned: Default::default(),
            handles: &handles,
            lighter_trading: &lt_trading,
            journal: &mut journal,
            engine: &mut engine,
            gateway: &gateway,
            exposure_ledger: &ledger,
            active_reservations: &mut active_reservations,
            watermark_guard: &mut wm_guard,
            started_mono_ns: sys_clock.now_monotonic_ns().0,
            clock: &sys_clock,
        };
        let exit_res = finalize_live_shutdown(
            &mut shm_feed,
            &mut ctx,
            &cfg,
            None,
            &hl_market,
            1,
            LiveLoopExit::SignalShutdown,
        )
        .await;
        hl_srv.abort();
        lt_srv.abort();
        let raw = std::fs::read_to_string(&jpath).unwrap();
        let _ = std::fs::remove_file(&jpath);

        let records: Vec<ExecutionJournalRecord> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<ExecutionJournalRecord>(l).unwrap())
            .collect();
        let log = actions.lock().unwrap().clone();
        if book_fail {
            assert!(exit_res.is_err());
            assert!(!log.iter().any(|a| a == "scheduleCancel"));
            assert!(
                !records
                    .iter()
                    .any(|r| matches!(r, ExecutionJournalRecord::CleanShutdown { .. }))
            );
            assert!(matches!(
                records.last(),
                Some(ExecutionJournalRecord::ShutdownUnverified { .. })
            ));
        } else {
            assert!(exit_res.is_ok(), "unexpected error: {exit_res:?}");
            assert_eq!(order_sizes.lock().unwrap().as_slice(), &["0.4".to_owned()]);
            assert_eq!(log, vec!["cancelByCloid".to_owned(), "order".to_owned()]);
            assert_eq!(engine.inv_entropy(), Decimal::ZERO);
            assert!(matches!(
                records.last(),
                Some(ExecutionJournalRecord::CleanShutdown { .. })
            ));
        }
    }
}

async fn shutdown_with_same_epoch_foreign_order(wal_only: bool, foreign_position: bool) {
    let owned_late_cloid = crate::execution::types::HyperliquidCloid::format(1, 9).to_string();
    let foreign_cloid = crate::execution::types::HyperliquidCloid::format(1, 1).to_string();
    let canceled_cloids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cc = Arc::clone(&canceled_cloids);
    let flatten_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::clone(&flatten_attempts);
    let hl_coin = EntropyLighterConfig::default().hl_coin;
    let foreign_srv = foreign_cloid.clone();
    let owned_srv = owned_late_cloid.clone();

    let (hl_url, hl_srv) = spawn_mock_json(move |ep, body| match ep {
        "/info" => {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            match v["type"].as_str().unwrap_or("") {
                "openOrders" | "frontendOpenOrders" => (
                    200,
                    "OK",
                    json!([{
                        "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "1.0",
                        "oid": 5555, "timestamp": 10_000, "cloid": foreign_srv, "origSz": "1.0"
                    }])
                    .to_string(),
                ),
                "orderStatus" => (
                    200,
                    "OK",
                    json!({
                        "status": "order",
                        "order": {
                            "order": {
                                "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "1.0",
                                "oid": 5556, "timestamp": 10_000, "cloid": owned_srv, "origSz": "1.0"
                            },
                            "status": "canceled",
                            "statusTimestamp": 10_100
                        }
                    })
                    .to_string(),
                ),
                "clearinghouseState" => (200, "OK", hl_state(&hl_coin, foreign_position.then_some("0.1"), 10_200)),
                "l2Book" => {
                    attempts.fetch_add(1, Ordering::AcqRel);
                    (503, "Service Unavailable", "{}".to_owned())
                }
                other => panic!("unexpected HL /info query: {other}"),
            }
        }
        "/exchange" => {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            let at = v["action"]["type"].as_str().unwrap_or("");
            if at == "order" {
                attempts.fetch_add(1, Ordering::AcqRel);
            }
            if at == "cancelByCloid" {
                if let Some(arr) = v["action"]["cancels"].as_array() {
                    let mut guard = cc.lock().unwrap();
                    for item in arr {
                        if let Some(c) = item["cloid"].as_str() {
                            guard.push(c.to_owned());
                        }
                    }
                }
                return (
                    200,
                    "OK",
                    json!({"status": "ok", "response": {"type": "cancel", "data": {"statuses": ["success"]}}})
                        .to_string(),
                );
            }
            (200, "OK", json!({"status": "ok", "response": {"type": "default"}}).to_string())
        }
        other => panic!("unexpected HL endpoint: {other}"),
    })
    .await;
    let (lt_url, lt_srv) = spawn_mock_json(|ep, _| match ep {
        "/api/v1/sendTx" | "/api/v1/sendTxBatch" => (
            200,
            "OK",
            json!({"code": 200, "tx_hash": "0xcancel"}).to_string(),
        ),
        "/api/v1/accountActiveOrders" => {
            (200, "OK", json!({"code": 200, "orders": []}).to_string())
        }
        "/api/v1/account" => (
            200,
            "OK",
            json!({
                "code": 200,
                "accounts": [{"index": 1, "positions": [], "transaction_time": 10_200}]
            })
            .to_string(),
        ),
        other => panic!("unexpected LT endpoint: {other}"),
    })
    .await;

    let (handles, cfg, hl_market) = test_handles(hl_url);
    let mut lt_trading = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
    lt_trading.test_auth_token = Some("fixture-read-auth");
    let sys_clock = SystemClock;
    let rel_clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
    let jpath = std::env::temp_dir().join(format!(
        "shutdown_owned_cloid_{}.jsonl",
        uuid::Uuid::new_v4()
    ));
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    if wal_only {
        journal
            .append(&ExecutionJournalRecord::IntentPendingCreate {
                client_id: crate::execution::types::HyperliquidCloid::format(1, 17).to_string(),
                venue: "entropy".to_owned(),
                market_id: 100_000,
                side: "buy".to_owned(),
                qty: "1.0".to_owned(),
                price: "100".to_owned(),
                journal_ns: JournalNs(500_000_000),
                kind: None,
            })
            .unwrap();
    }
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
    let res = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: owned_late_cloid.clone(),
            venue_id: VenueId::ENTROPY,
            market_id: VenueMarketId(100_000),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price_ticks: PriceTicks::new(10_000),
            lots: SizeLots::new(10),
            tick_size: d("0.01"),
            lot_size: d("0.1"),
            slippage_bps: Bps::ZERO,
            intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
            projected_exposure_usd: 100.0,
            daily_loss_breached: false,
            dms_valid: true,
            rate_budget_allowed: true,
            trace: LatencyTrace::new(),
        },
        &mut risk,
        &ledger,
        &rel_clock,
    )
    .unwrap();
    let disp = res
        .journal_with_kind(
            &mut journal,
            "entropy",
            JournalNs(1_000_000_000),
            Some("alo"),
        )
        .unwrap()
        .into_dispatched(rel_clock.now_monotonic_ns());
    let mut active_reservations = HashMap::new();
    let _ = settle_dispatched_leg_outcome::<()>(
        disp,
        Err(LegDispatchError::Uncertain {
            err: anyhow::anyhow!("late ack"),
            meta: Box::new(TrackedOrderMeta {
                leg: SequentialLeg::Entropy,
                client_id: owned_late_cloid.clone(),
                is_buy: true,
                qty: d("1.0"),
                limit_price: d("100.0"),
                sent_at_ms: 10_000,
                before_pos: if foreign_position {
                    d("0.1")
                } else {
                    Decimal::ZERO
                },
                hl_oid: Some(5556),
                lighter_coi: None,
                expires_after_ms: None,
            }),
        }),
        &mut active_reservations,
    );
    let mut engine =
        SequentialBasisEngine::new(cfg.clone(), SequentialLegConstraints::default(), 120_002, 1)
            .unwrap();
    let gateway =
        LiveVenueGateway::http_only(VenueId::ENTROPY, sys_clock, Arc::new(DummyGateway)).unwrap();
    let mut wm_guard = VenuePositionWatermarkGuard::default();
    let mut shm_feed = None;
    let mut ctx = LiveExecCtx {
        owned: Default::default(),
        handles: &handles,
        lighter_trading: &lt_trading,
        journal: &mut journal,
        engine: &mut engine,
        gateway: &gateway,
        exposure_ledger: &ledger,
        active_reservations: &mut active_reservations,
        watermark_guard: &mut wm_guard,
        started_mono_ns: sys_clock.now_monotonic_ns().0,
        clock: &sys_clock,
    };
    let exit_res = finalize_live_shutdown(
        &mut shm_feed,
        &mut ctx,
        &cfg,
        None,
        &hl_market,
        1,
        LiveLoopExit::SignalShutdown,
    )
    .await;
    hl_srv.abort();
    lt_srv.abort();
    let raw = std::fs::read_to_string(&jpath).unwrap();
    let last: ExecutionJournalRecord = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
    let _ = std::fs::remove_file(&jpath);
    assert_eq!(flatten_attempts.load(Ordering::Acquire), 0);
    if foreign_position {
        assert!(exit_res.is_err());
        assert!(matches!(
            last,
            ExecutionJournalRecord::ShutdownUnverified {
                unresolved_count: 0,
                ..
            }
        ));
    } else if wal_only {
        assert!(exit_res.is_err());
        assert!(matches!(
            last,
            ExecutionJournalRecord::ShutdownUnverified {
                unresolved_count: 1,
                ..
            }
        ));
    } else {
        assert!(exit_res.is_ok(), "unexpected error: {exit_res:?}");
        assert!(matches!(last, ExecutionJournalRecord::CleanShutdown { .. }));
    }
    let list = canceled_cloids.lock().unwrap().clone();
    let mut expected = vec![owned_late_cloid];
    if wal_only {
        expected.push(crate::execution::types::HyperliquidCloid::format(1, 17).to_string());
    }
    assert_eq!(list, expected);
    assert!(!list.contains(&foreign_cloid));
}

#[tokio::test]
async fn shutdown_cancels_only_owned_and_tracked_hl_cloids_ignoring_foreign_shared_orders() {
    shutdown_with_same_epoch_foreign_order(false, false).await;
}

#[tokio::test]
async fn journal_only_unresolved_intent_prevents_clean_shutdown_without_open_orders() {
    shutdown_with_same_epoch_foreign_order(true, false).await;
}

#[tokio::test]
async fn foreign_position_without_any_owned_fill_sends_no_flatten_and_blocks_restart() {
    shutdown_with_same_epoch_foreign_order(false, true).await;
}
