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
    VenueOrderConstraints,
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
    hl_orders: HashMap<String, Value>,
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
            hl_market: Some(hl_market),
            hl_account_time_ms: now_ms,
        },
    };
    (cfg, handles, journal, gateway, state, val)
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
            "/v1/orders" => (200, "OK", json!({"orders": m_arc.lock().unwrap().arc_orders}).to_string()),
            "/v1/fills" => (200, "OK", json!({"fills": m_arc.lock().unwrap().arc_fills}).to_string()),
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
            p if p.starts_with("/v1/bbo/") => (200, "OK", json!({
                "bestBid": {"price": arc_bid.to_string(), "size": "5"},
                "bestAsk": {"price": arc_ask.to_string(), "size": "5"},
                "lastSequenceId": 1, "globalSequenceId": 1, "timestamp": now_us,
            }).to_string()),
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
                match v["type"].as_str().unwrap_or("") {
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
                    "l2Book" => (200, "OK", json!({
                        "coin": hl_coin, "time": now_ms,
                        "levels": [
                            [{"px": hl_bid.to_string(), "sz": "5", "n": 1}],
                            [{"px": hl_ask.to_string(), "sz": "5", "n": 1}],
                        ]
                    }).to_string()),
                    "openOrders" => (200, "OK", "[]".to_owned()),
                    "orderStatus" => {
                        let cloid = v["oid"].as_str().unwrap_or("");
                        let g = m_hl.lock().unwrap();
                        match g.hl_orders.get(cloid) {
                            Some(ord) => (200, "OK", json!({"status": "order", "order": ord}).to_string()),
                            None => (200, "OK", json!({"status": "unknownOid"}).to_string()),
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
                g.hl_pos = if is_buy {
                    g.hl_pos + qty
                } else {
                    g.hl_pos - qty
                };
                g.hl_orders.insert(
                    cloid.clone(),
                    json!({
                        "order": {
                            "coin": hl_coin, "side": if is_buy { "B" } else { "A" },
                            "limitPx": ord["p"], "sz": "0",
                            "oid": oid, "timestamp": now_ms, "cloid": cloid,
                            "origSz": qty.normalize().to_string(),
                        },
                        "status": "filled",
                        "statusTimestamp": now_ms,
                    }),
                );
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

#[tokio::test]
async fn w6_7_sequential_hl_first_aborts_and_flattens_leg1_and_reconciles() {
    let mock = Arc::new(Mutex::new(MockVenueState::default()));
    let cfg_ref = example_cfg();
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &cfg_ref,
        Arc::clone(&mock),
        d("104.9"),
        d("105.0"),
        d("100.0"),
        d("100.1"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_w6_7_{}", uuid::Uuid::new_v4()));
    let (cfg, handles, journal, gateway, mut state, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("104.9"),
        d("105.0"),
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
    };
    let meta = PairOrderMeta {
        direction_arcus_buy: true,
        reduce_only: false,
        q: d("0.5"),
        arc_cid: journal.next_arcus_client_order_id().unwrap().to_string(),
        hl_cloid: format!("0x{}", uuid::Uuid::new_v4().simple()),
        intent_id: "w6-7-hl-first-abort".into(),
        kind: "enter_pair",
        arc_px: d("105.0"),
        arc_side: ArcusSide::Buy,
        arc_touch: d("105.0"),
        hl_touch: d("100.0"),
        xyz_limit_px: d("99.9"),
        leg_plan: LegOrderPlan {
            first_leg: BasisVenue::Hyperliquid,
            hedge_leg: BasisVenue::Arcus,
            first_leg_is_buy: false,
            hedge_leg_is_buy: true,
            hedge_fee_bps: 4.5,
            avoided_arcus_taker_on_hedge: false,
            rationale: "test_hl_first".into(),
        },
        arcus_fee_rate: 0.000225,
        hl_fee_rate: 0.00045,
        eval_now_ms: v.sampled_ms,
        lease_ok: true,
    };
    let latch = crate::runtime::app_harness::ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
    };

    let step = execute_sequential_hl_first(&ctx, &mut state, &v, &meta, &probe)
        .await
        .expect("w6-7 hl_first abort-and-flatten must converge");
    assert!(matches!(step, DispatchLoopStep::Continue));
    assert_eq!(state.engine.inv_xyz(), Decimal::ZERO);
    assert_eq!(state.engine.inv_arc(), Decimal::ZERO);
    assert_eq!(state.basis.arc.position(), Decimal::ZERO);
    let g = mock.lock().unwrap();
    assert_eq!(g.arc_placed.len(), 0, "Leg 2 Arcus hedge must be aborted");
    assert_eq!(
        g.hl_placed,
        vec![(false, false, d("0.5")), (true, true, d("0.5"))],
        "Leg 1 HL sell + reduce-only HL buy flatten must execute"
    );
    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn w6_6_sequential_arcus_first_abort_flatten_reconciles_without_pos_delta_deadlock() {
    let mock = Arc::new(Mutex::new(MockVenueState::default()));
    let cfg_ref = example_cfg();
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &cfg_ref,
        Arc::clone(&mock),
        d("100.0"),
        d("100.1"),
        d("95.0"),
        d("95.1"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_w6_6_{}", uuid::Uuid::new_v4()));
    let (cfg, handles, journal, gateway, mut state, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("100.0"),
        d("100.1"),
        d("95.0"),
        d("95.1"),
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
    };
    let meta = PairOrderMeta {
        direction_arcus_buy: true,
        reduce_only: false,
        q: d("0.5"),
        arc_cid: journal.next_arcus_client_order_id().unwrap().to_string(),
        hl_cloid: format!("0x{}", uuid::Uuid::new_v4().simple()),
        intent_id: "w6-6-arcus-first-abort".into(),
        kind: "enter_pair",
        arc_px: d("100.2"),
        arc_side: ArcusSide::Buy,
        arc_touch: d("100.1"),
        hl_touch: d("95.0"),
        xyz_limit_px: d("94.9"),
        leg_plan: LegOrderPlan {
            first_leg: BasisVenue::Arcus,
            hedge_leg: BasisVenue::Hyperliquid,
            first_leg_is_buy: true,
            hedge_leg_is_buy: false,
            hedge_fee_bps: 4.5,
            avoided_arcus_taker_on_hedge: true,
            rationale: "test_arcus_first".into(),
        },
        arcus_fee_rate: 0.000225,
        hl_fee_rate: 0.00045,
        eval_now_ms: v.sampled_ms,
        lease_ok: true,
    };
    let latch = crate::runtime::app_harness::ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
    };

    let step = execute_sequential_arcus_first(&ctx, &mut state, &v, &meta, &probe)
        .await
        .expect("w6-6 arcus_first abort-and-flatten must converge cleanly");
    assert!(matches!(step, DispatchLoopStep::Continue));
    assert_eq!(state.engine.inv_arc(), Decimal::ZERO);
    assert_eq!(state.basis.arc.position(), Decimal::ZERO);
    assert_eq!(state.engine.inv_xyz(), Decimal::ZERO);
    let g = mock.lock().unwrap();
    assert_eq!(g.hl_placed.len(), 0, "Leg 2 HL hedge must be aborted");
    assert_eq!(
        g.arc_placed,
        vec![(true, false, d("0.5")), (false, true, d("0.5"))],
        "Leg 1 Arcus buy + reduce-only Arcus sell flatten must execute"
    );
    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}
