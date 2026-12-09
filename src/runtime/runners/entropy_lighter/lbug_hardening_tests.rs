//! Offline regression tests for proactive hardening fixes `LBUG-024`–`LBUG-028`.

use super::live_exec::LiveExecCtx;
use super::reconcile::{LegDispatchError, TrackedOrderMeta, settle_dispatched_leg_outcome};
use super::reconcile_watermark::VenuePositionWatermarkGuard;
use super::shutdown::shutdown_flatten_if_needed;
use super::venues::{L1IsolationCheck, LighterMarketDetail, LiveHandles};
use super::ws_state::EntropyLighterWsBundle;
use crate::exchanges::hyperliquid::{
    HyperliquidInfo, HyperliquidTrading, Network as HlNetwork, PerpAsset as HlPerpAsset,
    PerpMarket as HlPerpMarket,
};
use crate::exchanges::lighter::{
    private_ws::{LighterPrivateWsEvent, LighterWsPosition},
    trading::{LighterCredentials, LighterDomain, LighterTrading},
    ws_session::LighterWsSession,
};
use crate::execution::PreTradeRiskPipeline;
use crate::execution::journal::ExecutionJournal;
use crate::execution::types::JournalNs;
use crate::order_tracker::OrderTracker;
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent,
};
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp, LiveVenueGateway};
use crate::shm_depth_reader::DEPTH_MAGIC_V12;
use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};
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
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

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

fn build_test_handles(
    hl_url: String,
    bundle: EntropyLighterWsBundle,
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
    let priv_hex = "11".repeat(40);
    let creds = LighterCredentials::from_env(|k| match k {
        "LIGHTER_ACCOUNT_INDEX" => Some("42".to_owned()),
        "LIGHTER_PRIVATE_KEY" => Some(priv_hex.clone()),
        "LIGHTER_API_KEY_INDEX" => Some("4".to_owned()),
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
        ws: bundle,
    };
    (handles, cfg, hl_market)
}

fn write_stale_test_shm(
    cfg: &mut EntropyLighterConfig,
    prefix: &str,
    entries: [(u8, f64, f64); 2],
) -> (std::path::PathBuf, std::path::PathBuf) {
    let uid = uuid::Uuid::new_v4();
    let dir = std::env::temp_dir();
    let bbo_path = dir.join(format!("{prefix}_bbo_{uid}.shm"));
    let depth_path = dir.join(format!("{prefix}_depth_{uid}.shm"));
    let version_hdr = NUM_SYMBOLS * 8;
    let mut bbo_buf = vec![0_u8; version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64];
    bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
    let stale_ms: u64 = 1_000;
    for (exch, bid, ask) in entries {
        let off = version_hdr + usize::from(exch) * 64;
        bbo_buf[off..off + 4].copy_from_slice(&2_u32.to_le_bytes());
        bbo_buf[off + 4] = 1;
        bbo_buf[off + 5] = exch;
        bbo_buf[off + 8..off + 16].copy_from_slice(&(stale_ms * 1_000_000).to_le_bytes());
        bbo_buf[off + 16..off + 24].copy_from_slice(&bid.to_le_bytes());
        bbo_buf[off + 24..off + 32].copy_from_slice(&5.0_f64.to_le_bytes());
        bbo_buf[off + 32..off + 40].copy_from_slice(&ask.to_le_bytes());
        bbo_buf[off + 40..off + 48].copy_from_slice(&4.0_f64.to_le_bytes());
        bbo_buf[off + 48..off + 56].copy_from_slice(&(stale_ms * 1_000_000).to_ne_bytes());
    }
    std::fs::write(&bbo_path, &bbo_buf).unwrap();
    let mut depth_buf = vec![0_u8; version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256];
    depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);
    std::fs::write(&depth_path, &depth_buf).unwrap();
    cfg.shm_book_feed.enabled = true;
    cfg.shm_book_feed.bbo_shm_path = bbo_path.display().to_string();
    cfg.shm_book_feed.depth_shm_path = depth_path.display().to_string();
    cfg.shm_book_feed.symbol_id = 0;
    cfg.shm_book_feed.entropy_exchange_id = 10;
    cfg.shm_book_feed.lighter_exchange_id = 2;
    (bbo_path, depth_path)
}

#[tokio::test]
async fn fetch_live_books_prefers_raw_shm_over_lighter_rest_and_gates_rest_on_waf() {
    let hl_hits = Arc::new(AtomicUsize::new(0));
    let lt_hits = Arc::new(AtomicUsize::new(0));
    let hl_hits_bg = Arc::clone(&hl_hits);
    let lt_hits_bg = Arc::clone(&lt_hits);
    let hl_coin = EntropyLighterConfig::default().hl_coin;
    let hl_coin_srv = hl_coin.clone();

    let (hl_url, hl_srv) = spawn_mock_json(move |_, _| {
        hl_hits_bg.fetch_add(1, Ordering::SeqCst);
        (
            200,
            "OK",
            json!({
                "coin": hl_coin_srv,
                "time": 1_700_000_000_000_u64,
                "levels": [
                    [{"px": "100.0", "sz": "5.0", "n": 1}],
                    [{"px": "100.1", "sz": "5.0", "n": 1}]
                ]
            })
            .to_string(),
        )
    })
    .await;

    let lt_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lt_addr = lt_listener.local_addr().unwrap();
    let lt_srv = tokio::spawn(async move {
        while let Ok((mut sock, _)) = lt_listener.accept().await {
            lt_hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 10\r\nConnection: close\r\n\r\naws-waf-ro")
                .await;
        }
    });

    let (handles, mut cfg, _) = build_test_handles(hl_url, EntropyLighterWsBundle::disabled());
    let (bbo_path, depth_path) = write_stale_test_shm(
        &mut cfg,
        "lbug024",
        [(10_u8, 100.0, 100.5), (2_u8, 100.25, 100.75)],
    );

    let clock = SystemClock;
    let mut no_shm = None;
    let err1 = super::venues::fetch_live_books_with_lighter_url(
        &mut no_shm,
        &handles,
        &format!("http://{lt_addr}"),
        &cfg,
        1_700_000_000_000,
        &clock,
    )
    .await;
    assert!(err1.is_err());
    assert!(
        handles.ws.waf_breaker.is_tripped(),
        "expected WAF breaker trip on 405; err1={err1:?}"
    );
    assert_eq!(lt_hits.load(Ordering::SeqCst), 1);

    let err2 = super::venues::fetch_live_books_with_lighter_url(
        &mut no_shm,
        &handles,
        &format!("http://{lt_addr}"),
        &cfg,
        1_700_000_000_000,
        &clock,
    )
    .await;
    assert!(err2.is_err());
    assert_eq!(lt_hits.load(Ordering::SeqCst), 1);

    let mut feed = super::ShmBookFeed::open_required(&cfg).unwrap();
    assert!(
        feed.as_mut()
            .unwrap()
            .read_books(&cfg, 1_700_000_000_000)
            .is_none()
    );
    assert!(feed.as_mut().unwrap().read_books_raw().is_some());
    let hits_before_shm = hl_hits.load(Ordering::SeqCst);
    let (eb, lb) = super::venues::fetch_live_books_with_lighter_url(
        &mut feed,
        &handles,
        &format!("http://{lt_addr}"),
        &cfg,
        1_700_000_000_000,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(eb.bid_px, d("100.0"));
    assert_eq!(lb.bid_px, d("100.25"));
    assert_eq!(lt_hits.load(Ordering::SeqCst), 1);
    assert_eq!(hl_hits.load(Ordering::SeqCst), hits_before_shm);

    let _ = std::fs::remove_file(&bbo_path);
    let _ = std::fs::remove_file(&depth_path);
    hl_srv.abort();
    lt_srv.abort();
}

#[tokio::test]
async fn shutdown_book_fetch_skips_stale_shm_and_uses_fresh_rest_or_fails_closed() {
    let hl_coin = EntropyLighterConfig::default().hl_coin;
    let hl_coin_srv = hl_coin.clone();
    let (hl_url, hl_srv) = spawn_mock_json(move |_, _| {
        (
            200,
            "OK",
            json!({
                "coin": hl_coin_srv,
                "time": 1_700_000_000_000_u64,
                "levels": [
                    [{"px": "101.0", "sz": "5.0", "n": 1}],
                    [{"px": "101.2", "sz": "5.0", "n": 1}]
                ]
            })
            .to_string(),
        )
    })
    .await;
    let (lt_url, lt_srv) = spawn_mock_json(|_, _| {
        (
            200,
            "OK",
            json!({
                "code": 200,
                "bids": [{"price": "101.1", "remaining_base_amount": "4.0"}],
                "asks": [{"price": "101.3", "remaining_base_amount": "4.0"}]
            })
            .to_string(),
        )
    })
    .await;

    let (handles, mut cfg, _) = build_test_handles(hl_url, EntropyLighterWsBundle::disabled());
    let (bbo_path, depth_path) = write_stale_test_shm(
        &mut cfg,
        "lbug040",
        [(10_u8, 80.0, 80.5), (2_u8, 80.25, 80.75)],
    );

    let mut feed = super::ShmBookFeed::open_required(&cfg).unwrap();
    let clock = SystemClock;
    let (eb, lb) = super::venues::fetch_fresh_books_for_shutdown_with_lighter_url(
        &mut feed,
        &handles,
        &lt_url,
        &cfg,
        1_700_000_000_000,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(eb.bid_px, d("101.0"));
    assert_eq!(lb.bid_px, d("101.1"));

    handles
        .ws
        .waf_breaker
        .trip("synthetic waf", 1_700_000_000_000);
    assert!(
        super::venues::fetch_fresh_books_for_shutdown_with_lighter_url(
            &mut feed,
            &handles,
            &lt_url,
            &cfg,
            1_700_000_000_001,
            &clock,
        )
        .await
        .is_err(),
        "shutdown book fetch must fail closed instead of pricing off stale raw SHM when REST is gated"
    );

    let _ = std::fs::remove_file(&bbo_path);
    let _ = std::fs::remove_file(&depth_path);
    hl_srv.abort();
    lt_srv.abort();
}

#[tokio::test]
async fn fetch_live_refresh_snapshot_skips_lighter_account_rest_when_throttled() {
    let hl_coin = EntropyLighterConfig::default().hl_coin;
    let (hl_url, hl_srv) =
        spawn_mock_json(move |_, _| (200, "OK", hl_state(&hl_coin, None, 10_500))).await;

    let lt_hits = Arc::new(AtomicUsize::new(0));
    let lt_hits_bg = Arc::clone(&lt_hits);
    let (lt_url, lt_srv) = spawn_mock_json(move |_, _| {
        lt_hits_bg.fetch_add(1, Ordering::SeqCst);
        (500, "Internal Server Error", String::new())
    })
    .await;

    let lt = LighterTrading::mock_multi_lane_test_client(&lt_url, 42, 4, Some(5), Some(6));
    let (_exec_tx_unused, exec_rx) = mpsc::channel::<crate::transport::ws_exec::WsExecEvent>(8);
    let (priv_tx, priv_rx) = mpsc::channel(32);
    let mut bundle = EntropyLighterWsBundle::disabled();
    let session = LighterWsSession::from_parts(
        LighterDomain::CoreTestnet,
        42,
        0,
        None,
        priv_rx,
        None,
        exec_rx,
        Arc::clone(&bundle.waf_breaker),
    );
    bundle.lighter_ws = Some(Arc::new(AsyncMutex::new(session)));
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreTestnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: Vec::new(),
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreTestnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![LighterWsPosition {
                market_id: 0,
                symbol: "ETH".to_owned(),
                sign: 1,
                size: d("0.2"),
                signed_position: d("0.2"),
                avg_entry_price: None,
                position_value: None,
                unrealized_pnl: None,
                realized_pnl: None,
                liquidation_price: None,
                transaction_time: Some(1_050),
            }],
            transaction_time: Some(1_050),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreTestnet,
            connection_epoch: 1,
        })
        .await
        .unwrap();
    assert!(!bundle.drain_and_gate_entry(1_100).await);

    let (handles, _, _) = build_test_handles(hl_url, bundle);
    let snap = super::venues::fetch_live_refresh_snapshot_with_lighter_url(
        &handles, &lt, &lt_url, 1_100, 321.5, false,
    )
    .await
    .unwrap();
    assert_eq!(lt_hits.load(Ordering::SeqCst), 0);
    assert_eq!(snap.lt_pos.position, d("0.2"));
    assert!((snap.lt_equity_usd - 321.5).abs() < 1e-9);
    assert!(!snap.lt_equity_fresh);

    hl_srv.abort();
    lt_srv.abort();
}

#[tokio::test]
async fn shutdown_flatten_polls_past_transient_open_order_and_flattens_residual() {
    let cloid = crate::execution::types::HyperliquidCloid::format(1, 21).to_string();
    let cloid_srv = cloid.clone();
    let hl_pos_state = Arc::new(AtomicUsize::new(1));
    let lt_active_hits = Arc::new(AtomicUsize::new(0));
    let ps = Arc::clone(&hl_pos_state);
    let lt_active_bg = Arc::clone(&lt_active_hits);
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
                                "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "0.7",
                                "oid": 8901, "timestamp": 10_000, "cloid": cloid_srv, "origSz": "1.0"
                            },
                            "status": "canceled",
                            "statusTimestamp": 10_100
                        }
                    })
                    .to_string(),
                ),
                "clearinghouseState" => {
                    let szi = (ps.load(Ordering::Acquire) > 0).then_some("0.3");
                    (200, "OK", hl_state(&hl_coin, szi, 10_300))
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
                other => panic!("unexpected HL info type: {other}"),
            }
        }
        "/exchange" => {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            if v["action"]["type"] == "order" {
                ps.store(0, Ordering::Release);
                (
                    200,
                    "OK",
                    json!({
                        "status": "ok",
                        "response": {
                            "type": "order",
                            "data": {"statuses": [{"filled": {"totalSz": "0.3", "avgPx": "100.0", "oid": 8902}}]}
                        }
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    "OK",
                    json!({"status": "ok", "response": {"type": "cancel", "data": {"statuses": ["success"]}}})
                        .to_string(),
                )
            }
        }
        other => panic!("unexpected HL endpoint: {other}"),
    })
    .await;

    let (lt_url, lt_srv) = spawn_mock_json(move |ep, _| match ep {
        "/api/v1/sendTx" | "/api/v1/sendTxBatch" => (
            200,
            "OK",
            json!({"code": 200, "tx_hash": "0xcancel"}).to_string(),
        ),
        "/api/v1/accountActiveOrders" => {
            let n = lt_active_bg.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                (
                    200,
                    "OK",
                    json!({
                        "code": 200,
                        "orders": [{
                            "order_index": 7701, "client_order_index": 555, "order_id": "7701",
                            "market_index": 0, "owner_account_index": 1,
                            "initial_base_amount": "0.1", "price": "100.0", "nonce": 1,
                            "remaining_base_amount": "0.1", "is_ask": false, "base_size": 0, "base_price": 0,
                            "filled_base_amount": "0", "filled_quote_amount": "0", "side": "buy",
                            "order_type": "limit", "time_in_force": "post-only", "reduce_only": false,
                            "trigger_price": "0", "order_expiry": 0, "status": "open",
                            "trigger_status": "na", "block_height": 0,
                            "timestamp": 10_000, "created_at": 10_000, "updated_at": 10_000
                        }]
                    })
                    .to_string(),
                )
            } else {
                (200, "OK", json!({"code": 200, "orders": []}).to_string())
            }
        }
        "/api/v1/account" => (
            200,
            "OK",
            json!({
                "code": 200,
                "accounts": [{"index": 1, "positions": [], "transaction_time": 10_400}]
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

    let (handles, mut cfg, hl_market) =
        build_test_handles(hl_url, EntropyLighterWsBundle::disabled());
    cfg.shm_book_feed.enabled = false;
    let mut lt_trading = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
    lt_trading.test_auth_token = Some("fixture-read-auth");
    let sys_clock = SystemClock;
    let rel_clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
    let jpath = std::env::temp_dir().join(format!(
        "shutdown_transient_open_{}.jsonl",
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
                client_id: cloid,
                is_buy: true,
                qty: d("1.0"),
                limit_price: d("100.0"),
                sent_at_ms: 10_000,
                before_pos: Decimal::ZERO,
                hl_oid: Some(8901),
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

    let outcome =
        shutdown_flatten_if_needed(&mut shm_feed, &mut ctx, &cfg, None, &hl_market, 10_500).await;
    hl_srv.abort();
    lt_srv.abort();
    let _ = std::fs::remove_file(&jpath);

    assert_eq!(outcome.cancel_errors, 0);
    assert_eq!(outcome.flatten_errors, 0);
    assert_eq!(outcome.venue_verify_errors, 0);
    assert_eq!(outcome.unresolved_venue_open_orders, 0);
    assert!(!outcome.residual_non_flat);
    assert!(lt_active_hits.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn run_flatten_once_rejects_when_process_lock_held() {
    let uid = uuid::Uuid::new_v4();
    let dir = std::env::temp_dir();
    let jpath = dir.join(format!("flatten_lock_{uid}.ndjson"));
    let cfg_path = dir.join(format!("flatten_lock_{uid}.toml"));
    let env_path = dir.join(format!("flatten_lock_{uid}.env"));
    let lock_path = jpath.with_extension("lock");

    let cfg = EntropyLighterConfig {
        journal_path: jpath.clone(),
        ..EntropyLighterConfig::default()
    };
    std::fs::write(&cfg_path, toml::to_string_pretty(&cfg).unwrap()).unwrap();
    std::fs::write(&env_path, "").unwrap();

    let _held = crate::runtime::app_harness::ProcessLockGuard::acquire(&lock_path).unwrap();
    let err = super::flatten_cli::run_flatten_once(&cfg_path, &env_path, &SystemClock)
        .await
        .expect_err("run_flatten_once must fail when live process lock is held");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("lock") || msg.contains("already running") || msg.contains("Resource"),
        "unexpected lock error message: {msg}"
    );

    drop(_held);
    let _ = std::fs::remove_file(&cfg_path);
    let _ = std::fs::remove_file(&env_path);
    let _ = std::fs::remove_file(&jpath);
    let _ = std::fs::remove_file(&lock_path);
}
