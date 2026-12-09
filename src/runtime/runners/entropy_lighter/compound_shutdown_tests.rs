use super::live_exec::LiveExecCtx;
use super::reconcile::{LegDispatchError, TrackedOrderMeta, settle_dispatched_leg_outcome};
use super::reconcile_watermark::VenuePositionWatermarkGuard;
use super::shutdown::{LiveLoopExit, finalize_live_shutdown, verify_and_settle_shutdown_venues};
use super::venues::{L1IsolationCheck, LighterMarketDetail, LiveHandles};
use crate::exchanges::hyperliquid::{
    HyperliquidInfo, HyperliquidTrading, Network as HlNetwork, PerpAsset as HlPerpAsset,
    PerpMarket as HlPerpMarket,
};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
use crate::execution::PreTradeRiskPipeline;
use crate::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
use crate::execution::types::{HyperliquidCloid, JournalNs};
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
            size_decimals: 2,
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

async fn run_compound_shutdown_scenario(second_disconnect: bool, owns_preexisting: bool) {
    let uncertain_cloid = HyperliquidCloid::format(1, 7).to_string();
    let same_epoch_foreign_cloid = HyperliquidCloid::format(1, 8).to_string();
    let foreign_cloid = HyperliquidCloid::format(999, 1).to_string();

    let hl_pos_state = Arc::new(AtomicUsize::new(1)); // 1 => +0.50 (+0.10 pre +0.40 fill); 0 => flat
    let ch_calls = Arc::new(AtomicUsize::new(0));
    let canceled_cloids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let actions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let order_sizes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let ps = Arc::clone(&hl_pos_state);
    let ch = Arc::clone(&ch_calls);
    let cc = Arc::clone(&canceled_cloids);
    let act_log = Arc::clone(&actions);
    let sz_log = Arc::clone(&order_sizes);
    let uc_srv = uncertain_cloid.clone();
    let oo_srv = same_epoch_foreign_cloid.clone();
    let fo_srv = foreign_cloid.clone();
    let hl_coin = EntropyLighterConfig::default().hl_coin;

    let (hl_url, hl_srv) = spawn_mock_json(move |ep, body| match ep {
        "/info" => {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            match v["type"].as_str().unwrap_or("") {
                "openOrders" | "frontendOpenOrders" => {
                    let already_canceled = cc.lock().unwrap().contains(&oo_srv);
                    let mut list = vec![json!({
                        "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "1.0",
                        "oid": 5555, "timestamp": 10_000, "cloid": fo_srv, "origSz": "1.0"
                    })];
                    if !already_canceled {
                        list.push(json!({
                            "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "0.5",
                            "oid": 5557, "timestamp": 10_000, "cloid": oo_srv, "origSz": "0.5"
                        }));
                    }
                    (200, "OK", serde_json::Value::Array(list).to_string())
                }
                "orderStatus" => (
                    200,
                    "OK",
                    json!({
                        "status": "order",
                        "order": {
                            "order": {
                                "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "0.6",
                                "oid": 8801, "timestamp": 10_000, "cloid": uc_srv, "origSz": "1.0"
                            },
                            "status": "canceled",
                            "statusTimestamp": 10_100
                        }
                    })
                    .to_string(),
                ),
                "clearinghouseState" => {
                    let n = ch.fetch_add(1, Ordering::AcqRel);
                    if second_disconnect && n >= 1 {
                        return (503, "Service Unavailable", "{}".to_owned());
                    }
                    let (szi, t_ms) = if ps.load(Ordering::Acquire) > 0 {
                        (Some("0.5"), 10_200)
                    } else {
                        (Some(if owns_preexisting { "0" } else { "0.1" }), 10_400)
                    };
                    (200, "OK", hl_state(&hl_coin, szi, t_ms))
                }
                "l2Book" => (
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
                ),
                other => panic!("unexpected HL /info query: {other}"),
            }
        }
        "/exchange" => {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            let at = v["action"]["type"].as_str().unwrap_or("unknown").to_owned();
            act_log.lock().unwrap().push(at.clone());
            if at == "cancelByCloid" {
                let mut count = 0usize;
                if let Some(arr) = v["action"]["cancels"].as_array() {
                    count = arr.len();
                    let mut g = cc.lock().unwrap();
                    for item in arr {
                        if let Some(c) = item["cloid"].as_str() {
                            g.push(c.to_owned());
                        }
                    }
                }
                let statuses = vec!["success"; count.max(1)];
                (
                    200,
                    "OK",
                    json!({"status": "ok", "response": {"type": "cancel", "data": {"statuses": statuses}}})
                        .to_string(),
                )
            } else if at == "order" {
                let ord_sz = v["action"]["orders"][0]["s"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                sz_log.lock().unwrap().push(ord_sz.clone());
                ps.store(0, Ordering::Release);
                (
                    200,
                    "OK",
                    json!({
                        "status": "ok",
                        "response": {
                            "type": "order",
                            "data": {
                                "statuses": [{"filled": {"totalSz": ord_sz, "avgPx": "100.0", "oid": 9903}}]
                            }
                        }
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    "OK",
                    json!({"status": "ok", "response": {"type": "default"}}).to_string(),
                )
            }
        }
        other => panic!("unexpected HL endpoint: {other}"),
    })
    .await;

    let lt_dust = if second_disconnect {
        "0.0005"
    } else {
        "0.00005"
    };
    let (lt_url, lt_srv) = spawn_mock_json(move |ep, _| match ep {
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
                "accounts": [{
                    "index": 1,
                    "transaction_time": 10_400,
                    "positions": [{
                        "market_id": 0,
                        "symbol": "ETH",
                        "sign": 1,
                        "position": lt_dust,
                        "avg_entry_price": "100",
                        "unrealized_pnl": "0",
                        "liquidation_price": "0"
                    }]
                }]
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

    let (handles, cfg, hl_market) = test_handles(hl_url);
    let mut lt_trading = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
    lt_trading.test_auth_token = Some("fixture-read-auth");
    let sys_clock = SystemClock;
    let rel_clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
    let jpath = std::env::temp_dir().join(format!(
        "compound_shutdown_{second_disconnect}_{}.jsonl",
        uuid::Uuid::new_v4()
    ));
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    journal
        .write_session_start(
            "entropy_lighter",
            "sequential_basis",
            &cfg.hl_coin,
            JournalNs(500_000_000),
        )
        .unwrap();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
    let res = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: uncertain_cloid.clone(),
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
                client_id: uncertain_cloid.clone(),
                is_buy: true,
                qty: d("1.0"),
                limit_price: d("100.0"),
                sent_at_ms: 10_000,
                before_pos: d("0.1"),
                hl_oid: Some(8801),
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
    let mut wm_guard = VenuePositionWatermarkGuard::seeded(9_000, 9_000)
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
    if owns_preexisting {
        ctx.owned.record(SequentialLeg::Entropy, true, d("0.1"));
    }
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
    drop(journal);
    hl_srv.abort();
    lt_srv.abort();

    let canceled = canceled_cloids.lock().unwrap().clone();
    assert!(canceled.contains(&uncertain_cloid));
    assert!(!canceled.contains(&same_epoch_foreign_cloid));
    assert!(!canceled.contains(&foreign_cloid));
    let expected = if owns_preexisting { "0.5" } else { "0.4" };
    assert_eq!(
        order_sizes.lock().unwrap().as_slice(),
        &[expected.to_owned()]
    );
    assert!(active_reservations.is_empty());
    assert_eq!(ledger.reserved_lots(), SizeLots::new(0));

    let raw = std::fs::read_to_string(&jpath).unwrap();
    let records: Vec<ExecutionJournalRecord> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<ExecutionJournalRecord>(l).unwrap())
        .collect();
    let act = actions.lock().unwrap().clone();
    let restart_check = ExecutionJournal::check_clean_restart(&jpath);
    let _ = std::fs::remove_file(&jpath);

    if second_disconnect || !owns_preexisting {
        assert!(exit_res.is_err());
        assert!(!act.iter().any(|a| a == "scheduleCancel"));
        assert!(matches!(
            records.last(),
            Some(ExecutionJournalRecord::ShutdownUnverified { .. })
        ));
        assert!(restart_check.is_err());
    } else {
        assert!(exit_res.is_ok(), "unexpected shutdown err: {exit_res:?}");
        assert!(!act.iter().any(|a| a == "scheduleCancel"));
        assert!(matches!(
            records.last(),
            Some(ExecutionJournalRecord::CleanShutdown { .. })
        ));
        assert!(
            restart_check.is_ok(),
            "expected clean restart: {restart_check:?}"
        );
    }
}

#[tokio::test]
async fn compound_shutdown_lost_ack_partial_fill_preexisting_dust_foreign_order_and_second_disconnect_blocks_restart()
 {
    run_compound_shutdown_scenario(true, true).await;
}

#[tokio::test]
async fn compound_shutdown_lost_ack_partial_fill_preexisting_dust_foreign_order_clean_flatten_allows_restart()
 {
    run_compound_shutdown_scenario(false, true).await;
}

#[tokio::test]
async fn same_market_foreign_inventory_survives_verified_owned_partial_fill_flatten() {
    run_compound_shutdown_scenario(false, false).await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_cancel_set_includes_locally_tracked_cois_signed_before_reservation() {
    use crate::order_tracker::OrderSide;
    use crate::types::{OrderCreatedV2Params, ShmPrivateEventV2};
    let tracker = OrderTracker::new();
    assert!(tracker.start_tracking_order(7_001, OrderSide::Buy, 100.0, 0.5, false));
    tokio::time::advance(std::time::Duration::from_secs(60)).await;
    tracker
        .apply_event(&ShmPrivateEventV2::order_created_with(
            OrderCreatedV2Params {
                sequence: 0,
                exchange_id: 2,
                symbol_id: 1,
                exchange_order_id: 90_001,
                client_order_id: 9_001,
                order_index: 90_001,
                price: 100.0,
                size: 0.5,
                is_ask: false,
                timestamp_ns: 0,
            },
        ))
        .unwrap();
    assert!(tracker.recovery_cois().contains(&9_001));
    let owned =
        super::shutdown::owned_lighter_cois([7_002, 0], tracker.locally_tracked_recovery_cois());
    assert_eq!(owned.into_iter().collect::<Vec<_>>(), vec![7_001, 7_002]);
}

#[tokio::test]
async fn foreign_lighter_open_order_does_not_block_clean_shutdown_while_owned_does() {
    let mk_lt_order = |coi: i64, oid: i64| {
        json!({
            "order_index": oid,
            "client_order_index": coi,
            "order_id": oid.to_string(),
            "market_index": 0,
            "owner_account_index": 1,
            "initial_base_amount": "0.10",
            "price": "100.00",
            "nonce": 10,
            "remaining_base_amount": "0.10",
            "is_ask": false,
            "base_size": 100000,
            "base_price": 10000,
            "filled_base_amount": "0",
            "filled_quote_amount": "0",
            "side": "buy",
            "type": "limit",
            "time_in_force": "post_only",
            "reduce_only": false,
            "trigger_price": "0",
            "order_expiry": 0,
            "status": "open",
            "trigger_status": "none",
            "block_height": 1,
            "timestamp": 10_000,
            "created_at": 10_000,
            "updated_at": 10_000
        })
    };

    let hl_coin = EntropyLighterConfig::default().hl_coin;
    for has_owned in [false, true] {
        let coin_srv = hl_coin.clone();
        let (hl_url, hl_srv) = spawn_mock_json(move |ep, body| match ep {
            "/info" => {
                let v: serde_json::Value = serde_json::from_str(body).unwrap();
                match v["type"].as_str().unwrap_or("") {
                    "openOrders" | "frontendOpenOrders" => (200, "OK", "[]".to_owned()),
                    "clearinghouseState" => (200, "OK", hl_state(&coin_srv, None, 10_200)),
                    other => panic!("unexpected HL /info: {other}"),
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

        let orders = if has_owned {
            vec![mk_lt_order(999_001, 80_001), mk_lt_order(77_001, 80_002)]
        } else {
            vec![mk_lt_order(999_001, 80_001)]
        };
        let orders_srv = Arc::new(orders);
        let (lt_url, lt_srv) = spawn_mock_json(move |ep, _| match ep {
            "/api/v1/accountActiveOrders" => {
                (200, "OK", json!({"code": 200, "orders": &*orders_srv}).to_string())
            }
            "/api/v1/account" => (
                200,
                "OK",
                json!({"code": 200, "accounts": [{"index": 1, "transaction_time": 10_200, "positions": []}]}).to_string(),
            ),
            "/api/v1/nextNonce" => (200, "OK", json!({"nonce": 1}).to_string()),
            "/api/v1/sendTx" | "/api/v1/sendTxBatch" => {
                (200, "OK", json!({"code": 200, "tx_hash": "0xcancel"}).to_string())
            }
            other => panic!("unexpected LT endpoint: {other}"),
        })
        .await;

        let (handles, cfg, hl_market) = test_handles(hl_url);
        if has_owned {
            assert!(handles.lighter_tracker.start_tracking_order(
                77_001,
                crate::order_tracker::OrderSide::Buy,
                100.0,
                0.1,
                false,
            ));
        }
        let mut lt_trading = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
        lt_trading.test_auth_token = Some("fixture-read-auth");
        let sys_clock = SystemClock;
        let jpath = std::env::temp_dir().join(format!(
            "lt_foreign_{has_owned}_{}.jsonl",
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
        let gateway =
            LiveVenueGateway::http_only(VenueId::ENTROPY, sys_clock, Arc::new(DummyGateway))
                .unwrap();
        let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
        let mut active_reservations = HashMap::new();
        let mut wm_guard = VenuePositionWatermarkGuard::seeded(9_000, 9_000);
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

        let mut outcome = super::FlattenOutcome::default();
        let _ = verify_and_settle_shutdown_venues(&mut ctx, &cfg, &mut outcome, 10_200).await;
        assert_eq!(outcome.venue_verify_errors, 0);
        assert_eq!(outcome.unresolved_venue_open_orders, usize::from(has_owned));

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
        let _ = std::fs::remove_file(&jpath);

        if has_owned {
            assert!(exit_res.is_err());
        } else {
            assert!(
                exit_res.is_ok(),
                "unexpected error with only foreign Lighter order: {exit_res:?}"
            );
        }
    }
}
