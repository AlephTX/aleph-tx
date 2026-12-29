use super::example_cfg;
use crate::daily_loss::{DailyLossGuard, utc_day_now};
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, Market as ArcusMarket,
    Network as ArcusNetwork, Side as ArcusSide,
};
use crate::exchanges::hyperliquid::{
    HyperliquidInfo, HyperliquidSigner, HyperliquidTrading, Network as HlNetwork, PerpAsset,
    PerpMarket, SharedNoncePool,
};
use crate::execution::{CancelLeaseSupervisor, PreTradeRiskPipeline};
use crate::runtime::live_dispatch::default_live_exposure_ledger;
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp, LiveVenueGateway};
use crate::runtime::runners::arcus_xyz::budget::build_multi_bucket_order_budget;
use crate::runtime::runners::arcus_xyz::live_exec::{DispatchLoopStep, ShutdownSignalProbe};
use crate::runtime::runners::arcus_xyz::live_exec_pair::PairOrderMeta;
use crate::runtime::runners::arcus_xyz::live_exec_seq::{
    execute_sequential_arcus_first, execute_sequential_hl_first,
};
use crate::runtime::runners::arcus_xyz::live_reconcile::{LiveMutableState, LiveStaticCtx};
use crate::runtime::runners::arcus_xyz::preflight::{LiveHandles, to_arcus_snapshot};
use crate::runtime::runners::arcus_xyz::risk::{
    EquityBasis, MtmStopStore, PersistentHaltGate, account_scopes, update_dynamic_equity_cap,
};
use crate::runtime::runners::arcus_xyz::venues::{Valuation, VenueSnapshot};
use crate::strategy::arcus_xyz_basis::{
    ArcusXyzBasisConfig, ArcusXyzBasisEngine, BasisExecutionMode, BasisJournal, BasisJournalEvent,
    SequentialLeg2Decision, VenueOrderConstraints, plan_sequential_leg2,
};
use crate::strategy::oneleg::{BasisVenue, LegOrderPlan};
use crate::transport::http_rest::RestOutcome;
use aleph_domain::{Clock, SystemClock, VenueId, VenueMarketId};
use aleph_exec::{GatewayError, ReconcileSnapshot};
use async_trait::async_trait;
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const HL_KEY: &str = "0x0101010101010101010101010101010101010101010101010101010101010101";
const ACCOUNT_ADDR: &str = "0x1111111111111111111111111111111111111111";

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

struct TestGatewayBackend;

#[async_trait]
impl LiveGatewayBackend for TestGatewayBackend {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        RestOutcome::Rejected {
            status: 501,
            message: "unused in seq test".to_owned(),
        }
    }

    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        let now_ns = SystemClock.now_unix_ns();
        Ok(ReconcileSnapshot {
            venue_id: VenueId::ARCUS,
            market_id,
            observed_unix_ns: now_ns,
            open_orders: Vec::new(),
            fill_watermark_unix_ns: now_ns,
        })
    }
}

pub(in crate::runtime::runners::arcus_xyz) async fn spawn_mock_json(
    handler: impl Fn(&str, &str) -> (u16, &'static str, String) + Send + Sync + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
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
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            let (status, reason, body) = h(path, &String::from_utf8_lossy(&body_buf));
            if status == 0 {
                // Hold only this synthetic public response past the caller's deadline.
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                continue;
            }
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

#[derive(Default)]
struct MockVenueState {
    arc_pos: Decimal,
    hl_pos: Decimal,
    arc_placed: Vec<(bool, bool, Decimal)>,
    hl_placed: Vec<(bool, bool, Decimal)>,
    arc_orders: Vec<Value>,
    arc_fills: Vec<Value>,
    delay_first_fill_page: bool,
    stale_public_book: bool,
    stall_arc_book: bool,
    arc_book_reads: u32,
    hl_book_reads: u32,
    reads_at_unwind: Option<(u32, u32)>,
    stale_public_hedge: bool,
    hl_order_arrived: Option<Arc<tokio::sync::Notify>>,
    hl_orders: HashMap<String, Value>,
    hl_orders_by_oid: HashMap<u64, Value>,
    hl_hide_cloid_lookup: bool,
    hl_require_arcus_before_oid_found: bool,
    hl_oid_lookup_hits: u32,
    hl_reject_ioc: bool,
    hl_last_limit_px: Option<Decimal>,
    arc_fail_schedule_cancel_remaining: u32,
    arc_cancel_all_hits: u32,
    hl_info_counts: HashMap<String, u32>,
}

fn hl_state_json(coin: &str, pos: Decimal, time_ms: u64) -> String {
    let asset_positions = if pos.is_zero() {
        Vec::new()
    } else {
        vec![
            json!({"position": {"coin": coin, "szi": pos.normalize().to_string(), "unrealizedPnl": "0"}}),
        ]
    };
    json!({
        "marginSummary": {"accountValue": "1000", "totalNtlPos": "0", "totalMarginUsed": "0"},
        "assetPositions": asset_positions,
        "withdrawable": "1000",
        "time": time_ms
    })
    .to_string()
}

pub(in crate::runtime::runners::arcus_xyz) fn setup_test_env(
    arc_url: String,
    hl_url: String,
    root: &PathBuf,
    arc_bid: Decimal,
    arc_ask: Decimal,
    hl_bid: Decimal,
    hl_ask: Decimal,
) -> (
    ArcusXyzBasisConfig,
    LiveHandles,
    BasisJournal,
    LiveVenueGateway<SystemClock>,
    LiveMutableState,
    Valuation,
) {
    fs::create_dir_all(root).unwrap();
    let mut cfg = example_cfg();
    cfg.execution_mode = BasisExecutionMode::SequentialBounded;
    cfg.require_arcus_cancel_lease = false;
    cfg.shm_book_feed.enabled = false;
    cfg.canary_max_order_usd = 200.0;
    cfg.canary_max_total_notional_usd = 500.0;
    cfg.max_notional_usd = 500.0;
    cfg.clip_usd = 100.0;
    cfg.journal_path = root.join("journal.jsonl");
    cfg.daily_loss_state_path = root.join("daily_loss.json");
    cfg.halt_state_path = Some(root.join("halt_state.json"));

    let arc_info = ArcusInfo::new(ArcusNetwork::Testnet)
        .unwrap()
        .with_test_url(arc_url.clone());
    let arc_signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), ACCOUNT_ADDR, 0).unwrap();
    let arc_trading = ArcusTrading::new(ArcusNetwork::Testnet, arc_signer)
        .unwrap()
        .with_test_url(arc_url);
    let arc_market = ArcusMarket {
        market_id: 7,
        market_display_name: cfg.arcus_symbol.clone(),
        status: "ONLINE".into(),
        contract_type: "PERPETUAL".into(),
        base_asset: "ANT".into(),
        quote_asset: "USD".into(),
        tick_size: d("0.1"),
        step_size: d("0.1"),
        tick_tiers: Vec::new(),
        min_order_size: d("0.1"),
        max_order_size: d("100"),
        min_order_notional: d("5"),
        oracle_price: None,
        index_price: None,
        mark_price: None,
        funding_rate: None,
        next_funding_rate: None,
        next_funding_at: None,
    };

    let hl_info = HyperliquidInfo::new(HlNetwork::Testnet)
        .unwrap()
        .with_test_url(hl_url);
    let hl_signer = HyperliquidSigner::from_private_key(HL_KEY).unwrap();
    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        None,
        SharedNoncePool::default(),
    )
    .unwrap();
    let hl_market = PerpMarket {
        asset_id: 100_000,
        asset: PerpAsset {
            name: cfg.hl_coin.clone(),
            sz_decimals: 2,
            max_leverage: 10,
            is_delisted: false,
            growth_mode: Some("enabled".into()),
            deployer_fee_scale: Some("1.0".into()),
        },
        collateral_token: Some(0),
        mark_price: (hl_bid + hl_ask) * d("0.5"),
        oracle_price: (hl_bid + hl_ask) * d("0.5"),
        hourly_funding: Decimal::ZERO,
        open_interest: d("1000"),
    };

    let scopes = account_scopes(&cfg.network, ACCOUNT_ADDR, 0, ACCOUNT_ADDR);
    let handles = LiveHandles {
        scopes: scopes.clone(),
        _account_locks: Vec::new(),
        arc_account: ArcusAccount::new(ACCOUNT_ADDR, 0).unwrap(),
        arc_account_index: 0,
        arc_info,
        arc_trading,
        arc_market: arc_market.clone(),
        hl_account: ACCOUNT_ADDR.to_owned(),
        hl_using_vault: false,
        hl_info,
        hl_trading,
        hl_ws_exec: None,
        hl_private_ws: None,
        hl_market: hl_market.clone(),
        inv_arc: Decimal::ZERO,
        inv_xyz: Decimal::ZERO,
        hl_equity: d("1000"),
        arc_equity: d("1000"),
        preflight_margins: [
            crate::strategy::arcus_xyz_basis::arcus_margin_snapshot(1000.0, 0.0, None),
            crate::strategy::arcus_xyz_basis::hl_margin_snapshot(1000.0, 0.0, None),
        ],
    };
    let journal = BasisJournal::open_and_check_restart(cfg.journal_path.clone()).unwrap();
    journal
        .append(&BasisJournalEvent::SessionStart {
            network: cfg.network.clone(),
            arcus_symbol: cfg.arcus_symbol.clone(),
            hl_coin: cfg.hl_coin.clone(),
            dry_run: cfg.dry_run,
            journal_ms: SystemClock.now_unix_ms(),
        })
        .unwrap();
    let basis = EquityBasis::restore(&cfg, &scopes, d("1000")).unwrap();
    let gateway =
        LiveVenueGateway::http_only(VenueId::ARCUS, SystemClock, Arc::new(TestGatewayBackend))
            .unwrap();
    let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
    engine.set_constraints(
        VenueOrderConstraints::from_markets(&arc_market, &hl_market.asset).unwrap(),
    );
    let dynamic_max_notional_usd = update_dynamic_equity_cap(&mut engine, &cfg, 1000.0, 1000.0);
    let daily_loss = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        1000.0,
        utc_day_now(),
    )
    .unwrap();
    let halt_gate = PersistentHaltGate::open(cfg.halt_state_path.clone()).unwrap();
    let mtm_store = MtmStopStore::open(&cfg);
    let state = LiveMutableState {
        shm_feed: None,
        engine,
        basis,
        daily_loss,
        halt_gate,
        mtm_store,
        dms_supervisor: CancelLeaseSupervisor::new(10).unwrap(),
        order_budget: build_multi_bucket_order_budget(&cfg).unwrap(),
        risk_pipeline: PreTradeRiskPipeline::new(cfg.max_notional_usd).unwrap(),
        session_eq: 1000.0,
        dynamic_max_notional_usd,
        consecutive_poll_errors: 0,
        consecutive_lease_errors: 0,
        consecutive_residual_rejects: 0,
        last_arc_snap: None,
        cached_account: None,
        arcus_order_rate_limited: false,
        hl_order_rate_limited: false,
        pending_markouts: VecDeque::new(),
        last_snapshot_mono_ns: None,
        process_started_mono_ns: SystemClock.now_monotonic_ns().0,
        skip_basis_persist: false,
    };

    let now_ms = SystemClock.now_unix_ms();
    let arc_snap = to_arcus_snapshot(
        &crate::exchanges::arcus::Book {
            best_bid: Some(crate::exchanges::arcus::BookLevel {
                price: arc_bid,
                size: d("5"),
            }),
            best_ask: Some(crate::exchanges::arcus::BookLevel {
                price: arc_ask,
                size: d("5"),
            }),
            last_sequence_id: 1,
            global_sequence_id: 1,
            timestamp: now_ms.saturating_mul(1_000),
        },
        now_ms,
    )
    .unwrap();
    let hl_book = crate::exchanges::hyperliquid::L2Book {
        coin: cfg.hl_coin.clone(),
        time: now_ms,
        levels: [
            vec![crate::exchanges::hyperliquid::BookLevel {
                px: hl_bid.to_string(),
                sz: "5".into(),
            }],
            vec![crate::exchanges::hyperliquid::BookLevel {
                px: hl_ask.to_string(),
                sz: "5".into(),
            }],
        ],
    }
    .validated_book()
    .unwrap();
    let val = Valuation {
        sampled_mono_ns: SystemClock.now_monotonic_ns().0,
        sampled_ms: now_ms,
        arc: arc_snap,
        hl: hl_book,
        hl_rx: now_ms,
        account: VenueSnapshot {
            core_time: now_ms,
            inv_arc: Decimal::ZERO,
            inv_xyz: Decimal::ZERO,
            hl_equity: d("1000"),
            arc_equity: d("1000"),
            arc_margin_used: Decimal::ZERO,
            hl_margin_used: Decimal::ZERO,
            hl_liq_px: None,
            hl_oracle_px: Some(hl_bid),
            hl_oracle_request_ms: Some(now_ms),
            hl_market: Some(hl_market),
            hl_account_time_ms: now_ms,
        },
    };
    (cfg, handles, journal, gateway, state, val)
}

pub(super) fn refresh_valuation_clock(v: &mut Valuation) {
    let now_ms = SystemClock.now_unix_ms();
    v.sampled_mono_ns = SystemClock.now_monotonic_ns().0;
    v.sampled_ms = now_ms;
    v.arc.source_ms = now_ms;
    v.arc.receipt_ms = now_ms;
    v.hl.bbo.timestamp_ms = now_ms;
    v.hl_rx = now_ms;
    v.account.core_time = now_ms;
    v.account.hl_account_time_ms = now_ms;
    if v.account.hl_oracle_request_ms.is_some() {
        v.account.hl_oracle_request_ms = Some(now_ms);
    }
}

async fn spawn_test_servers(
    cfg: &ArcusXyzBasisConfig,
    mock: Arc<Mutex<MockVenueState>>,
    arc_bid: Decimal,
    arc_ask: Decimal,
    hl_bid: Decimal,
    hl_ask: Decimal,
) -> (
    String,
    tokio::task::JoinHandle<()>,
    String,
    tokio::task::JoinHandle<()>,
) {
    let seq = Arc::new(AtomicU64::new(1));
    let arc_sym = cfg.arcus_symbol.clone();
    let m_arc = Arc::clone(&mock);
    let seq_arc = Arc::clone(&seq);
    let arc_fut = spawn_mock_json(move |path, body| {
        let ep = path.split('?').next().unwrap_or(path);
        let now_us = SystemClock.now_unix_ms().saturating_mul(1_000);
        match ep {
            "/v1/placeOrder" => {
                let v: Value = serde_json::from_str(body).unwrap();
                let cid = v["clientId"].as_str().unwrap().to_owned();
                let is_buy = v["orderSide"].as_str().unwrap() == "BUY";
                let ro = v["reduceOnly"].as_bool().unwrap();
                let qty = d(v["quantity"].as_str().unwrap());
                let px = d(v["price"].as_str().unwrap());
                let fill_px = if is_buy { arc_ask } else { arc_bid };
                let idx = seq_arc.fetch_add(1, Ordering::Relaxed);
                let oid = format!("arc-ord-{idx}");
                let mut g = m_arc.lock().unwrap();
                if ro { g.reads_at_unwind = Some((g.arc_book_reads, g.hl_book_reads)); }
                g.arc_placed.push((is_buy, ro, qty));
                g.arc_pos = if is_buy { g.arc_pos + qty } else { g.arc_pos - qty };
                g.arc_orders.push(json!({
                    "orderId": oid, "clientId": cid, "marketId": 7,
                    "side": if is_buy { "BUY" } else { "SELL" }, "status": "FILLED",
                    "price": px.normalize().to_string(), "originalSize": qty.normalize().to_string(),
                    "remainingSize": "0", "createdAt": now_us, "updatedAt": now_us,
                }));
                g.arc_fills.push(json!({
                    "tradeId": format!("arc-fill-{idx}"), "orderId": format!("arc-ord-{idx}"),
                    "clientId": v["clientId"], "marketId": 7,
                    "side": if is_buy { "BUY" } else { "SELL" },
                    "size": qty.normalize().to_string(), "price": fill_px.normalize().to_string(),
                    "fee": "0.01", "role": "TAKER", "createdAt": now_us,
                }));
                (202, "Accepted", json!({"status": "ACCEPTED", "orderId": format!("arc-ord-{idx}"), "clientId": v["clientId"]}).to_string())
            }
            p if p.starts_with("/v1/order/") => {
                let oid = p.trim_start_matches("/v1/order/");
                let g = m_arc.lock().unwrap();
                match g.arc_orders.iter().find(|o| o["orderId"].as_str() == Some(oid)) {
                    Some(ord) => (200, "OK", ord.to_string()),
                    None => (404, "Not Found", "{}".to_owned()),
                }
            }
            "/v1/openOrders" => (200, "OK", json!({"orders": []}).to_string()),
            "/v1/cancelAllOrders" => {
                m_arc.lock().unwrap().arc_cancel_all_hits += 1;
                (
                    202,
                    "Accepted",
                    json!({"status": "CANCEL_ALL_ACKNOWLEDGED"}).to_string(),
                )
            }
            "/v1/scheduleCancel" => {
                let mut g = m_arc.lock().unwrap();
                if g.arc_fail_schedule_cancel_remaining > 0 {
                    g.arc_fail_schedule_cancel_remaining -= 1;
                    (503, "Service Unavailable", r#"{"error":"transient"}"#.to_owned())
                } else {
                    let v: Value = serde_json::from_str(body).unwrap_or_default();
                    (
                        200,
                        "OK",
                        json!({
                            "address": ACCOUNT_ADDR,
                            "accountIndex": 0,
                            "time": v["time"],
                            "status": if v["time"].is_null() { "disarmed" } else { "scheduled" }
                        })
                        .to_string(),
                    )
                }
            }
            "/v1/orders" => (200, "OK", json!({"orders": m_arc.lock().unwrap().arc_orders}).to_string()),
            "/v1/fills" => {
                let mut venue = m_arc.lock().unwrap();
                let rows = if std::mem::take(&mut venue.delay_first_fill_page) { Vec::new() } else { venue.arc_fills.clone() };
                (200, "OK", json!({"fills":rows}).to_string())
            }

            "/v1/account" => (200, "OK", json!({
                "accountIndex": 0, "address": ACCOUNT_ADDR,
                "netQuoteBalance": "1000", "equity": "1000", "freeCollateral": "1000", "sequenceNumber": 1
            }).to_string()),
            "/v1/positions" => {
                let pos = m_arc.lock().unwrap().arc_pos;
                let mut positions = BTreeMap::new();
                if !pos.is_zero() {
                    positions.insert("7".to_owned(), json!({
                        "marketId": 7, "marketDisplayName": arc_sym,
                        "side": if pos > Decimal::ZERO { "LONG" } else { "SHORT" },
                        "size": pos.normalize().to_string(),
                    }));
                }
                (200, "OK", json!({"positions": positions}).to_string())
            }
            p if p.starts_with("/v1/bbo/") => {
                let mut g = m_arc.lock().unwrap();
                g.arc_book_reads += 1;
                if g.stall_arc_book { return (0,"",String::new()); }
                (200, "OK", json!({
                "bestBid": {"price": arc_bid.to_string(), "size": "5"},
                "bestAsk": {"price": arc_ask.to_string(), "size": "5"},
                "lastSequenceId": 1, "globalSequenceId": 1, "timestamp": if g.stale_public_book { 0 } else { now_us },
            }).to_string())},
            other => panic!("unexpected Arcus endpoint: {other}"),
        }
    });

    let hl_coin = cfg.hl_coin.clone();
    let m_hl = Arc::clone(&mock);
    let seq_hl = Arc::clone(&seq);
    let hl_fut = spawn_mock_json(move |path, body| {
        let now_ms = SystemClock.now_unix_ms();
        match path.split('?').next().unwrap_or(path) {
            "/info" => {
                let v: Value = serde_json::from_str(body).unwrap();
                let req_type = v["type"].as_str().unwrap_or("");
                *m_hl
                    .lock()
                    .unwrap()
                    .hl_info_counts
                    .entry(req_type.to_owned())
                    .or_insert(0) += 1;
                match req_type {
                    "clearinghouseState" => {
                        let g = m_hl.lock().unwrap();
                        let pos = if v["dex"].as_str().unwrap_or("") == "xyz" { g.hl_pos } else { Decimal::ZERO };
                        (200, "OK", hl_state_json(&hl_coin, pos, now_ms))
                    }
                    "perpDexs" => (200, "OK", json!([null, {"name": "xyz", "fullName": "xyz"}]).to_string()),
                    "metaAndAssetCtxs" => (200, "OK", json!([
                        {"universe": [{"name": hl_coin, "szDecimals": 2, "maxLeverage": 10, "growthMode": "enabled", "deployerFeeScale": "1.0"}], "collateralToken": 0},
                        [{"funding": "0", "markPx": hl_bid.to_string(), "oraclePx": hl_bid.to_string(), "openInterest": "1000"}]
                    ]).to_string()),
                    "l2Book" => {
                        let mut g = m_hl.lock().unwrap();
                        g.hl_book_reads += 1;
                        (200, "OK", json!({
                        "coin": hl_coin, "time": if g.stale_public_hedge { 0 } else { now_ms },
                        "levels": [
                            [{"px": hl_bid.to_string(), "sz": "5", "n": 1}],
                            [{"px": hl_ask.to_string(), "sz": "5", "n": 1}],
                        ]
                    }).to_string())},
                    "openOrders" => (200, "OK", "[]".to_owned()),
                    "orderStatus" => {
                        let mut g = m_hl.lock().unwrap();
                        if let Some(cloid) = v["oid"].as_str() {
                            if g.hl_hide_cloid_lookup {
                                (200, "OK", json!({"status": "unknownOid"}).to_string())
                            } else {
                                match g.hl_orders.get(cloid) {
                                    Some(ord) => {
                                        (200, "OK", json!({"status": "order", "order": ord}).to_string())
                                    }
                                    None => (200, "OK", json!({"status": "unknownOid"}).to_string()),
                                }
                            }
                        } else if let Some(oid) = v["oid"].as_u64() {
                            g.hl_oid_lookup_hits += 1;
                            if g.hl_require_arcus_before_oid_found && g.arc_placed.is_empty() {
                                (200, "OK", json!({"status": "unknownOid"}).to_string())
                            } else {
                                match g.hl_orders_by_oid.get(&oid) {
                                    Some(ord) => {
                                        (200, "OK", json!({"status": "order", "order": ord}).to_string())
                                    }
                                    None => (200, "OK", json!({"status": "unknownOid"}).to_string()),
                                }
                            }
                        } else {
                            (200, "OK", json!({"status": "unknownOid"}).to_string())
                        }
                    }
                    other => panic!("unexpected HL /info query: {other}"),
                }
            }
            "/exchange" => {
                let v: Value = serde_json::from_str(body).unwrap();
                let ord = &v["action"]["orders"][0];
                let is_buy = ord["b"].as_bool().unwrap();
                let ro = ord["r"].as_bool().unwrap();
                let qty = d(ord["s"].as_str().unwrap());
                let cloid = ord["c"].as_str().unwrap().to_owned();
                let fill_px = if is_buy { hl_ask } else { hl_bid };
                let oid = 9000 + seq_hl.fetch_add(1, Ordering::Relaxed);
                let mut g = m_hl.lock().unwrap();
                g.hl_placed.push((is_buy, ro, qty));
                g.hl_last_limit_px = ord["p"].as_str().and_then(|s| s.parse::<Decimal>().ok());
                if let Some(arrived) = &g.hl_order_arrived {
                    arrived.notify_one();
                }
                if g.hl_reject_ioc {
                    g.hl_orders.insert(
                        cloid.clone(),
                        json!({
                            "order": {
                                "coin": hl_coin, "side": if is_buy { "B" } else { "A" },
                                "limitPx": ord["p"], "sz": qty.normalize().to_string(),
                                "oid": oid, "timestamp": now_ms, "cloid": cloid,
                                "origSz": qty.normalize().to_string(),
                            },
                            "status": "iocCancelRejected",
                            "statusTimestamp": now_ms,
                        }),
                    );
                    return (
                        200,
                        "OK",
                        json!({
                            "status": "ok",
                            "response": {"type": "order", "data": {"statuses": [{
                                "error": "Order could not immediately match against any resting orders."
                            }]}}
                        })
                        .to_string(),
                    );
                }
                g.hl_pos = if is_buy {
                    g.hl_pos + qty
                } else {
                    g.hl_pos - qty
                };
                let filled_ord = json!({
                    "order": {
                        "coin": hl_coin, "side": if is_buy { "B" } else { "A" },
                        "limitPx": ord["p"], "sz": "0",
                        "oid": oid, "timestamp": now_ms, "cloid": cloid,
                        "origSz": qty.normalize().to_string(),
                    },
                    "status": "filled",
                    "statusTimestamp": now_ms,
                });
                g.hl_orders.insert(cloid.clone(), filled_ord.clone());
                g.hl_orders_by_oid.insert(oid, filled_ord);
                (200, "OK", json!({
                    "status": "ok",
                    "response": {"type": "order", "data": {"statuses": [{
                        "filled": {"totalSz": qty.normalize().to_string(), "avgPx": fill_px.to_string(), "oid": oid}
                    }]}}
                }).to_string())
            }
            other => panic!("unexpected HL endpoint: {other}"),
        }
    });
    let ((au, at), (hu, ht)) = tokio::join!(arc_fut, hl_fut);
    (au, at, hu, ht)
}

mod fast_hedge;
mod hl_alo;
mod recovery;
mod zero_fill;

#[tokio::test]
async fn reduce_only_exit_always_closes_surviving_leg2_even_on_adverse_move() {
    use crate::runtime::runners::arcus_xyz::live_exec_seq_recovery::{
        SequentialRecovery, plan_verified_followup,
    };
    let mock = Arc::new(Mutex::new(MockVenueState::default()));
    // Extreme adverse move on Arcus (95.0 vs HL Leg-1 exit fill 100.0): for an entry this would
    // AbortAndFlattenLeg1, but for reduce_only exit Leg 1 is already flat so Leg 2 MUST close.
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &example_cfg(),
        Arc::clone(&mock),
        d("95.0"),
        d("95.1"),
        d("100.0"),
        d("100.1"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_ro_exit_{}", uuid::Uuid::new_v4()));
    let (cfg, handles, journal, gateway, _, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("95.0"),
        d("95.1"),
        d("100.0"),
        d("100.1"),
    );
    let clock = SystemClock;
    let ctx = LiveStaticCtx {
        pegs: tokio::sync::watch::channel(Default::default()).1,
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
    let plan = LegOrderPlan {
        first_leg: BasisVenue::Hyperliquid,
        hedge_leg: BasisVenue::Arcus,
        first_leg_is_buy: true,
        hedge_leg_is_buy: false,
        hedge_fee_bps: 2.25,
        avoided_arcus_taker_on_hedge: false,
        rationale: "exit_hl_first".into(),
    };
    let mut rec = SequentialRecovery::new(clock.now_monotonic_ns().0);
    let decision =
        plan_verified_followup(&ctx, None, &v, &plan, true, d("0.5"), d("100.1"), &mut rec)
            .await
            .unwrap();
    assert!(
        matches!(
            decision,
            SequentialLeg2Decision::DispatchBoundedHedge {
                hedge_venue: BasisVenue::Arcus,
                hedge_is_buy: false,
                qty,
                ..
            } if qty == d("0.5")
        ),
        "reduce_only exit must always dispatch Leg-2 close on surviving venue, got: {decision:?}"
    );
    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}
