use super::live_exec::LiveExecCtx;
use super::reconcile::{LegDispatchError, TrackedOrderMeta, settle_dispatched_leg_outcome};
use super::reconcile_watermark::{
    RefreshDecision, VenuePositionWatermarkGuard, reconcile_lighter_order_with_budget,
    verify_lighter_order_terminal_detail,
};
use super::shutdown::{LiveLoopExit, finalize_live_shutdown, verify_and_settle_shutdown_venues};
use super::venues::{L1IsolationCheck, LighterMarketDetail, LiveHandles};
use super::{FlattenOutcome, can_write_clean_shutdown};
use crate::daily_loss::DailyLossGuard;
use crate::exchange::{
    OrderParams as LighterOrderParams, OrderType as LighterOrderType, Side as LighterSide,
};
use crate::exchanges::hyperliquid::{
    HyperliquidInfo, HyperliquidTrading, Network as HlNetwork, PerpAsset as HlPerpAsset,
    PerpMarket as HlPerpMarket,
};
use crate::exchanges::lighter::trading::pre_send::PlaceOrderPreSendError;
use crate::exchanges::lighter::trading::recovery::HistoricalOrder;
use crate::exchanges::lighter::trading::{
    LighterCredentials, LighterDomain, LighterTrading, PositionEvidence,
};
use crate::execution::PreTradeRiskPipeline;
use crate::execution::journal::ExecutionJournal;
use crate::execution::types::JournalNs;
use crate::order_tracker::{OrderSide as TrackerSide, OrderTracker};
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent,
};
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp, LiveVenueGateway};
use crate::strategy::basis_core::{BasisMarketContext, NormalizedLegBook};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialAction, SequentialBasisEngine, SequentialBooksInput,
    SequentialLeg, SequentialLegConstraints, SequentialLegTerminalInput, SessionBandsConfig,
    ShortfallOutcome,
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

struct TestGateway;

#[async_trait]
impl LiveGatewayBackend for TestGateway {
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

async fn spawn_http_json(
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

async fn spawn_flat_lt_server(tx_time: u64) -> (String, tokio::task::JoinHandle<()>) {
    spawn_http_json(move |ep, _| match ep {
        "/api/v1/nextNonce" => (200, "OK", json!({"nonce": 1}).to_string()),
        "/api/v1/sendTx" | "/api/v1/sendTxBatch" => (
            200,
            "OK",
            json!({"code": 200, "tx_hash": "0xcancelall"}).to_string(),
        ),
        "/api/v1/accountActiveOrders" => {
            (200, "OK", json!({"code": 200, "orders": []}).to_string())
        }
        "/api/v1/account" => (
            200,
            "OK",
            json!({
                "code": 200,
                "accounts": [{"index": 1, "positions": [], "transaction_time": tx_time}]
            })
            .to_string(),
        ),
        other => panic!("unexpected LT endpoint: {other}"),
    })
    .await
}

fn hl_state_json(coin: &str, szi: Option<&str>, time_ms: u64) -> String {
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

fn build_test_handles(
    hl_url: String,
    lighter_tracker: Arc<OrderTracker>,
) -> (LiveHandles, EntropyLighterConfig, HlPerpMarket) {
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
    let creds = LighterCredentials::from_env(|k| match k {
        "LIGHTER_ACCOUNT_INDEX" => Some("1".to_owned()),
        "LIGHTER_PRIVATE_KEY" => Some("11".repeat(40)),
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
        lighter_tracker,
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

#[tokio::test]
async fn hl_delayed_zero_snapshot_after_fill_is_rejected_on_refresh_and_shutdown() {
    let mut guard = VenuePositionWatermarkGuard::default();
    guard.record_unverified_entropy_fill(1_000, d("1.0"));
    assert!(matches!(
        guard.accept_refresh_with_positions(1_001, Some(Decimal::ZERO), None, false),
        RefreshDecision::RejectUnverifiedEntropyFill {
            snapshot_ms: 1_001,
            since_ms: 1_000,
            ..
        }
    ));
    assert!(matches!(
        guard.accept_refresh_with_positions(0, Some(Decimal::ZERO), None, false),
        RefreshDecision::RejectStaleEntropy { snapshot_ms: 0, .. }
    ));

    for hl_snapshot_time in [1_001_u64, 0_u64] {
        let hl_coin = EntropyLighterConfig::default().hl_coin;
        let (hl_url, hl_srv) = spawn_http_json(move |ep, body| match ep {
            "/info" => {
                let v: serde_json::Value = serde_json::from_str(body).unwrap();
                match v["type"].as_str().unwrap_or("") {
                    "openOrders" | "frontendOpenOrders" => (200, "OK", "[]".to_owned()),
                    "clearinghouseState" => {
                        (200, "OK", hl_state_json(&hl_coin, None, hl_snapshot_time))
                    }
                    other => panic!("unexpected HL /info query: {other}"),
                }
            }
            "/exchange" => (
                200,
                "OK",
                json!({"status": "ok", "response": {"type": "default"}}).to_string(),
            ),
            other => panic!("unexpected HL endpoint: {other}"),
        })
        .await;
        let (lt_url, lt_srv) = spawn_flat_lt_server(1_001).await;

        let (handles, cfg, _) = build_test_handles(hl_url, Arc::new(OrderTracker::new()));
        let mut lt_trading = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
        lt_trading.test_auth_token = Some("fixture-read-auth");
        let sys_clock = SystemClock;
        let jpath = std::env::temp_dir().join(format!(
            "hl_wm_{}_{}.jsonl",
            hl_snapshot_time,
            uuid::Uuid::new_v4()
        ));
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let mut engine = SequentialBasisEngine::new(
            cfg.clone(),
            SequentialLegConstraints::default(),
            120_002,
            1,
        )
        .unwrap();
        engine.reconcile_positions(d("1.0"), Decimal::ZERO, 1_000, 1_000, 1_000);
        let gateway =
            LiveVenueGateway::http_only(VenueId::ENTROPY, sys_clock, Arc::new(TestGateway))
                .unwrap();
        let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
        let mut active_reservations = HashMap::new();
        let mut wm_guard = VenuePositionWatermarkGuard::default();
        wm_guard.record_unverified_entropy_fill(1_000, d("1.0"));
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
        let mut outcome = FlattenOutcome::default();
        let _ = verify_and_settle_shutdown_venues(&mut ctx, &cfg, &mut outcome, 1_005).await;
        hl_srv.abort();
        lt_srv.abort();
        let _ = std::fs::remove_file(&jpath);

        assert_eq!(engine.inv_entropy(), d("1.0"));
        assert!(outcome.venue_verify_errors >= 1);
        assert!(!can_write_clean_shutdown(
            engine.inv_entropy(),
            engine.inv_lighter(),
            0,
            Some(&outcome),
        ));
    }

    assert_eq!(
        guard.accept_refresh_with_positions(1_002, Some(d("1.0")), None, false),
        RefreshDecision::Accept {
            entropy_ms: 1_002,
            lighter_tx_time: 0,
        }
    );
}

#[tokio::test]
async fn hl_shutdown_cancels_open_resting_order_and_settles_fill_without_touching_account_dms() {
    let cloid = crate::execution::types::HyperliquidCloid::format(1, 7).to_string();
    for fail_cancel in [false, true] {
        let open_present = Arc::new(AtomicBool::new(true));
        let actions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let op = Arc::clone(&open_present);
        let act_log = Arc::clone(&actions);
        let cloid_srv = cloid.clone();
        let hl_coin = EntropyLighterConfig::default().hl_coin;

        let (hl_url, hl_srv) = spawn_http_json(move |ep, body| match ep {
            "/info" => {
                let v: serde_json::Value = serde_json::from_str(body).unwrap();
                let is_open = op.load(Ordering::Acquire);
                match v["type"].as_str().unwrap_or("") {
                    "openOrders" | "frontendOpenOrders" => {
                        let body = if is_open {
                            json!([{
                                "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "0.6",
                                "oid": 8801, "timestamp": 10_000, "cloid": cloid_srv, "origSz": "1.0"
                            }])
                            .to_string()
                        } else {
                            "[]".to_owned()
                        };
                        (200, "OK", body)
                    }
                    "orderStatus" => {
                        let (status, ts) = if is_open { ("open", 10_050) } else { ("canceled", 10_100) };
                        (
                            200,
                            "OK",
                            json!({
                                "status": "order",
                                "order": {
                                    "order": {
                                        "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "0.6",
                                        "oid": 8801, "timestamp": 10_000, "cloid": cloid_srv, "origSz": "1.0"
                                    },
                                    "status": status,
                                    "statusTimestamp": ts
                                }
                            })
                            .to_string(),
                        )
                    }
                    "clearinghouseState" => (
                        200,
                        "OK",
                        hl_state_json(&hl_coin, Some(if is_open { "-0.4" } else { "0" }), 10_200),
                    ),
                    other => panic!("unexpected HL /info query: {other}"),
                }
            }
            "/exchange" => {
                let v: serde_json::Value = serde_json::from_str(body).unwrap();
                let action_type = v["action"]["type"].as_str().unwrap_or("unknown").to_owned();
                act_log.lock().unwrap().push(action_type.clone());
                if action_type == "cancelByCloid" {
                    if fail_cancel {
                        (500, "Internal Server Error", json!({"status": "err", "response": "fail"}).to_string())
                    } else {
                        op.store(false, Ordering::Release);
                        (200, "OK", json!({"status": "ok", "response": {"type": "cancel", "data": {"statuses": ["success"]}}}).to_string())
                    }
                } else {
                    (200, "OK", json!({"status": "ok", "response": {"type": "default"}}).to_string())
                }
            }
            other => panic!("unexpected HL endpoint: {other}"),
        })
        .await;
        let (lt_url, lt_srv) = spawn_flat_lt_server(10_200).await;

        let (handles, cfg, hl_market) = build_test_handles(hl_url, Arc::new(OrderTracker::new()));
        let mut lt_trading = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
        lt_trading.test_auth_token = Some("fixture-read-auth");
        let sys_clock = SystemClock;
        let rel_clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
        let tag = uuid::Uuid::new_v4();
        let jpath = std::env::temp_dir().join(format!("hl_sd_{fail_cancel}_{tag}.jsonl"));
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
                    before_pos: d("-0.4"),
                    hl_oid: Some(8801),
                    lighter_coi: None,
                    expires_after_ms: None,
                }),
            }),
            &mut active_reservations,
        );
        let mut engine = SequentialBasisEngine::new(
            cfg.clone(),
            SequentialLegConstraints::default(),
            120_002,
            1,
        )
        .unwrap();
        let gateway =
            LiveVenueGateway::http_only(VenueId::ENTROPY, sys_clock, Arc::new(TestGateway))
                .unwrap();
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
        ctx.owned.record(SequentialLeg::Entropy, false, d("0.4"));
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
        let log = actions.lock().unwrap().clone();
        if fail_cancel {
            assert!(exit_res.is_err());
            assert!(!log.iter().any(|a| a == "scheduleCancel"));
        } else {
            assert!(exit_res.is_ok(), "unexpected error: {exit_res:?}");
            assert!(active_reservations.is_empty());
            assert_eq!(log, vec!["cancelByCloid".to_owned()]);
            assert!(raw.contains("\"filled_qty\":\"0.4\""));
            assert!(
                raw.contains("\"clean_shutdown\""),
                "missing clean_shutdown record: {raw}"
            );
        }
    }
}

#[tokio::test]
async fn lighter_real_tracker_two_round_open_close_clears_reduce_only_pending_after_terminal() {
    let nonce_seq = Arc::new(AtomicUsize::new(1));
    let round_coi = Arc::new(AtomicUsize::new(0));
    let ns = Arc::clone(&nonce_seq);
    let rc = Arc::clone(&round_coi);
    let (url, srv) = spawn_http_json(move |ep, _| match ep {
        "/api/v1/nextNonce" => (200, "OK", json!({"nonce": ns.fetch_add(1, Ordering::AcqRel)}).to_string()),
        "/api/v1/sendTx" => (200, "OK", json!({"code": 200, "tx_hash": "0xround"}).to_string()),
        "/api/v1/accountActiveOrders" => (200, "OK", json!({"code": 200, "orders": []}).to_string()),
        "/api/v1/accountOrders" => (
            200,
            "OK",
            json!({
                "code": 200,
                "orders": [{
                    "client_order_index": rc.load(Ordering::Acquire),
                    "market_index": 0,
                    "owner_account_index": 1,
                    "filled_base_amount": "1.0",
                    "filled_quote_amount": "100.0",
                    "status": "filled",
                    "transaction_time": 40_000
                }]
            })
            .to_string(),
        ),
        "/api/v1/account" => (
            200,
            "OK",
            json!({"code": 200, "accounts": [{"index": 1, "positions": [], "transaction_time": 40_000}]})
                .to_string(),
        ),
        other => panic!("unexpected LT endpoint: {other}"),
    })
    .await;

    let tracker = Arc::new(OrderTracker::new());
    let mut trading = LighterTrading::mock_multi_lane_test_client(&url, 1, 7, None, None);
    trading.test_auth_token = Some("fixture-read-auth");
    trading.set_order_tracker(Arc::clone(&tracker));

    tracker.force_sync_position(1.0);
    let r1 = trading
        .place_order_with_pre_send_hook(
            LighterOrderParams {
                side: LighterSide::Sell,
                size: 1.0,
                price: 99.5,
                order_type: LighterOrderType::Ioc,
                reduce_only: true,
            },
            |_| Ok(()),
        )
        .await
        .unwrap();
    round_coi.store(
        usize::try_from(r1.client_order_index).unwrap(),
        Ordering::Release,
    );
    assert!(tracker.reduce_only_pending_exposure(TrackerSide::Sell) > 0.99);

    let confirmed = reconcile_lighter_order_with_budget(
        &trading,
        "cl-r1",
        r1.client_order_index,
        false,
        d("1.0"),
        d("1.0"),
        None,
    )
    .await
    .unwrap();
    trading
        .confirm_tracker_order_terminal(
            r1.client_order_index,
            confirmed.filled_qty,
            confirmed.after_pos,
        )
        .unwrap();
    assert_eq!(tracker.reduce_only_pending_exposure(TrackerSide::Sell), 0.0);

    tracker.force_sync_position(0.0);
    tracker.force_sync_position(1.0);
    let r2 = trading
        .place_order_with_pre_send_hook(
            LighterOrderParams {
                side: LighterSide::Sell,
                size: 1.0,
                price: 99.5,
                order_type: LighterOrderType::Ioc,
                reduce_only: true,
            },
            |_| Ok(()),
        )
        .await;
    srv.abort();
    assert!(
        r2.is_ok(),
        "Round 2 reduce-only close should not be blocked after Round 1 terminal settlement: {r2:?}"
    );
}

#[tokio::test]
async fn lighter_post_sign_failure_preserves_exact_decimal_for_0_3_lots() {
    let (url, srv) = spawn_http_json(|ep, _| match ep {
        "/api/v1/nextNonce" => (200, "OK", json!({"nonce": 5}).to_string()),
        "/api/v1/sendTx" => (503, "Service Unavailable", "{}".to_owned()),
        other => panic!("unexpected LT endpoint: {other}"),
    })
    .await;

    let trading = LighterTrading::mock_multi_lane_test_client(&url, 1, 7, None, None);
    let err = trading
        .place_order_with_pre_send_hook(
            LighterOrderParams {
                side: LighterSide::Buy,
                size: 0.3,
                price: 100.25,
                order_type: LighterOrderType::Ioc,
                reduce_only: false,
            },
            |id| {
                assert_eq!(id.normalized_size_dec, d("0.3"));
                assert_eq!(id.normalized_price_dec, d("100.25"));
                Ok(())
            },
        )
        .await
        .unwrap_err();
    srv.abort();

    let (coi, exact_qty) = match err {
        PlaceOrderPreSendError::PostSign { identity, .. } => {
            assert_eq!(identity.normalized_size_dec, d("0.3"));
            assert_ne!(
                Decimal::from_f64_retain(0.3_f64).unwrap(),
                identity.normalized_size_dec
            );
            (identity.client_order_index, identity.normalized_size_dec)
        }
        other => panic!("expected PostSign error, got {other:?}"),
    };

    let now = Instant::now();
    let hist = vec![HistoricalOrder {
        client_order_index: coi,
        market_index: 0,
        owner_account_index: 0,
        filled_base_amount: d("0.3"),
        filled_quote_amount: Some(d("30.075")),
        status: "filled".to_owned(),
        transaction_time: 20_000,
    }];
    let after_ev = PositionEvidence {
        account_index: 0,
        market_id: 0,
        position: d("0.3"),
        transaction_time: Some(20_000),
        requested_at: now,
        received_at: now,
    };
    let confirmed = verify_lighter_order_terminal_detail(
        coi,
        true,
        Decimal::ZERO,
        exact_qty,
        &[],
        &hist,
        &after_ev,
    )
    .unwrap()
    .expect("0.3 full fill must verify cleanly against exact 0.3 order_qty");
    assert_eq!(confirmed.filled_qty, d("0.3"));
}

#[test]
fn sequential_basis_preserves_unknown_fill_vwap_without_limit_price_fabrication() {
    let cfg = EntropyLighterConfig {
        persist_ms: 0,
        require_reference_oracle_for_entry: false,
        entry_bp: 5.0,
        session_bands: SessionBandsConfig {
            enabled: false,
            ..SessionBandsConfig::default()
        },
        ..EntropyLighterConfig::default()
    };
    let mut engine =
        SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_002, 1).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();
    let e_book =
        NormalizedLegBook::from_l1(1_000, 1_000, d("99.90"), d("5.0"), d("99.92"), d("5.0"))
            .unwrap();
    let l_book =
        NormalizedLegBook::from_l1(1_000, 1_000, d("100.18"), d("5.0"), d("100.20"), d("5.0"))
            .unwrap();
    let (cid1, qty1) = match engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: 1_005,
            mono_ns: 1_000_000,
            entropy_book: &e_book,
            lighter_book: &l_book,
            daily_loss: &guard,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    ) {
        SequentialAction::DispatchLeg1 { client_id, qty, .. } => (client_id, qty),
        other => panic!("expected DispatchLeg1, got {other:?}"),
    };
    let (cid2, leg2_limit_px) = match engine
        .on_leg1_terminal(SequentialLegTerminalInput {
            now_ms: 1_010,
            mono_ns: 2_000_000,
            client_id: &cid1,
            venue_order_id: Some("hl-1"),
            filled_qty: qty1,
            avg_fill_px: d("99.92"),
            fee_usd: 0.02,
            status_label: "filled",
            entropy_book: &e_book,
            lighter_book: &l_book,
            daily_loss: &guard,
        })
        .unwrap()
    {
        SequentialAction::DispatchLeg2 {
            client_id,
            limit_price,
            ..
        } => (client_id, limit_price),
        other => panic!("expected DispatchLeg2, got {other:?}"),
    };
    assert!(leg2_limit_px > Decimal::ZERO);
    let _ = engine
        .on_leg2_terminal(SequentialLegTerminalInput {
            now_ms: 1_015,
            mono_ns: 3_000_000,
            client_id: &cid2,
            venue_order_id: Some("lt-1"),
            filled_qty: qty1,
            avg_fill_px: Decimal::ZERO,
            fee_usd: 0.0,
            status_label: "filled",
            entropy_book: &e_book,
            lighter_book: &l_book,
            daily_loss: &guard,
        })
        .unwrap();
    let rec = engine.is_records().last().unwrap();
    assert_eq!(rec.fill_leg2_px, Decimal::ZERO);
    assert!(rec.fill_price_unknown && rec.fee_unknown);
    assert_eq!(rec.outcome, ShortfallOutcome::PairedFillUnverified);
}
