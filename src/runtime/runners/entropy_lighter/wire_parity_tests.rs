use super::live_exec::{LiveExecCtx, LiveLegOrder, execute_live_leg};
use super::reconcile_watermark::VenuePositionWatermarkGuard;
use super::venues::{L1IsolationCheck, LighterMarketDetail, LiveHandles};
use crate::exchanges::hyperliquid::{
    HyperliquidInfo, HyperliquidTrading, Network as HlNetwork, PerpAsset as HlPerpAsset,
    PerpMarket as HlPerpMarket,
};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
use crate::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
use crate::order_tracker::OrderTracker;
use crate::runtime::live_dispatch::RelativeMonotonicClock;
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp, LiveVenueGateway};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialBasisEngine, SequentialLeg, SequentialLegConstraints,
};
use crate::transport::http_rest::RestOutcome;
use aleph_domain::{Clock, SizeLots, SystemClock, VenueId, VenueMarketId};
use aleph_exec::{
    ExecutionIntentKind, ExposureReservationLedger, GatewayError, OmsTimeInForce, ReconcileSnapshot,
};
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

struct ParityGatewayBackend {
    venue_id: VenueId,
    clock: SystemClock,
}

#[async_trait]
impl LiveGatewayBackend for ParityGatewayBackend {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        RestOutcome::Rejected {
            status: 501,
            message: "unused in direct leg parity test".to_owned(),
        }
    }

    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> std::result::Result<ReconcileSnapshot, GatewayError> {
        let now_ns = self.clock.now_unix_ns();
        Ok(ReconcileSnapshot {
            venue_id: self.venue_id,
            market_id,
            observed_unix_ns: now_ns,
            open_orders: Vec::new(),
            fill_watermark_unix_ns: now_ns,
        })
    }
}

async fn read_req(reader: &mut BufReader<tokio::net::TcpStream>) -> Option<(String, String)> {
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
        return None;
    }
    let mut content_len = 0usize;
    loop {
        let mut hdr = String::new();
        reader.read_line(&mut hdr).await.ok()?;
        if hdr.trim().is_empty() {
            break;
        }
        if let Some(v) = hdr.to_ascii_lowercase().strip_prefix("content-length:") {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut buf = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut buf).await.ok()?;
    }
    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
    let endpoint = path.split('?').next().unwrap_or("/").to_owned();
    Some((endpoint, String::from_utf8_lossy(&buf).into_owned()))
}

async fn write_json(reader: &mut BufReader<tokio::net::TcpStream>, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = reader.get_mut().write_all(resp.as_bytes()).await;
    let _ = reader.get_mut().shutdown().await;
}

async fn spawn_hl_parity_mock() -> (
    String,
    Arc<Mutex<Vec<serde_json::Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = Arc::clone(&seen);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(stream);
            let Some((endpoint, body)) = read_req(&mut reader).await else {
                continue;
            };
            let resp = match endpoint.as_str() {
                "/info" => {
                    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                    match v["type"].as_str().unwrap_or("") {
                        "clearinghouseState" => json!({
                            "marginSummary": {
                                "accountValue": "5000",
                                "totalNtlPos": "0",
                                "totalMarginUsed": "0"
                            },
                            "assetPositions": [],
                            "withdrawable": "5000",
                            "time": 10_000
                        })
                        .to_string(),
                        other => panic!("unexpected HL /info type in parity test: {other}"),
                    }
                }
                "/exchange" => {
                    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let sz = v["action"]["orders"][0]["s"]
                        .as_str()
                        .unwrap_or("0")
                        .to_owned();
                    let px = v["action"]["orders"][0]["p"]
                        .as_str()
                        .unwrap_or("0")
                        .to_owned();
                    s.lock().unwrap().push(v);
                    json!({
                        "status": "ok",
                        "response": {
                            "type": "order",
                            "data": {
                                "statuses": [{"filled": {"oid": 42, "totalSz": sz, "avgPx": px}}]
                            }
                        }
                    })
                    .to_string()
                }
                other => panic!("unexpected HL endpoint: {other}"),
            };
            write_json(&mut reader, &resp).await;
        }
    });
    (url, seen, task)
}

async fn spawn_lt_parity_mock() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let filled = Arc::new(AtomicBool::new(false));
    let fl = Arc::clone(&filled);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(stream);
            let Some((endpoint, _body)) = read_req(&mut reader).await else {
                continue;
            };
            let resp = match endpoint.as_str() {
                "/api/v1/nextNonce" => json!({"code": 200, "nonce": 1}).to_string(),
                "/api/v1/sendTx" => {
                    fl.store(true, Ordering::Release);
                    json!({"code": 200, "tx_hash": "0xltwire"}).to_string()
                }
                "/api/v1/accountActiveOrders" => json!({"code": 200, "orders": []}).to_string(),
                "/api/v1/accountOrders" => json!({
                    "code": 200,
                    "orders": [{
                        "client_order_index": 1000,
                        "market_index": 0,
                        "owner_account_index": 1,
                        "status": "filled",
                        "filled_base_amount": "1.0",
                        "filled_quote_amount": "100.12",
                        "transaction_time": 20_000
                    }]
                })
                .to_string(),
                "/api/v1/account" => {
                    let positions = if fl.load(Ordering::Acquire) {
                        vec![json!({
                            "market_id": 0,
                            "symbol": "ETH",
                            "sign": 1,
                            "position": "1.0",
                            "avg_entry_price": "100.12",
                            "unrealized_pnl": "0",
                            "liquidation_price": "0"
                        })]
                    } else {
                        Vec::new()
                    };
                    json!({
                        "code": 200,
                        "accounts": [{
                            "index": 1,
                            "positions": positions,
                            "transaction_time": 20_000
                        }]
                    })
                    .to_string()
                }
                other => panic!("unexpected Lighter endpoint: {other}"),
            };
            write_json(&mut reader, &resp).await;
        }
    });
    (url, task)
}

#[tokio::test]
async fn entropy_and_lighter_wire_requests_match_journal_intents_after_precision_quantization() {
    let (hl_url, hl_seen, hl_srv) = spawn_hl_parity_mock().await;
    let (lt_url, lt_srv) = spawn_lt_parity_mock().await;

    let hl_info = HyperliquidInfo::new(HlNetwork::Testnet)
        .unwrap()
        .with_test_url(hl_url);
    let hl_trading = HyperliquidTrading::unsigned_for_test(hl_info.clone());
    let mut lt_trading = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
    lt_trading.test_auth_token = Some("fixture-read-auth");

    let priv_hex = "11".repeat(40);
    let creds = LighterCredentials::from_env(|k| match k {
        "LIGHTER_ACCOUNT_INDEX" => Some("1".to_owned()),
        "LIGHTER_PRIVATE_KEY" => Some(priv_hex.clone()),
        "LIGHTER_API_KEY_INDEX" => Some("7".to_owned()),
        "LIGHTER_CHAIN_ID" => Some("300".to_owned()),
        _ => None,
    })
    .unwrap();

    let cfg = EntropyLighterConfig {
        max_notional_usd: 5_000.0,
        canary_max_order_usd: 2_000.0,
        canary_max_total_notional_usd: 5_000.0,
        ..EntropyLighterConfig::default()
    };
    let hl_asset = HlPerpAsset {
        name: cfg.hl_coin.clone(),
        sz_decimals: 2,
        max_leverage: 10,
        is_delisted: false,
        growth_mode: None,
        deployer_fee_scale: None,
    };
    let constraints = SequentialLegConstraints::from_markets(&hl_asset, 2, 2).unwrap();
    let hl_market = HlPerpMarket {
        asset_id: 100_000,
        asset: hl_asset,
        collateral_token: None,
        mark_price: d("1234.5"),
        oracle_price: d("1234.5"),
        hourly_funding: Decimal::ZERO,
        open_interest: d("1000"),
    };
    let handles = LiveHandles {
        cfg: cfg.clone(),
        hl_account: "0x1111111111111111111111111111111111111111".to_owned(),
        hl_user_abstraction: None,
        hl_initial_time_ms: 0,
        hl_info,
        hl_trading,
        hl_market,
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
        constraints,
        l1_isolation: L1IsolationCheck {
            isolated: true,
            warning: None,
        },
        hl_equity_usd: 5_000.0,
        lighter_equity_usd: 5_000.0,
        lighter_margin_used_usd: None,
        lighter_account_type: Some(0),
        lighter_transaction_time: 10_000,
        shm_verified: false,
        flat_start_verified: true,
        ws: super::ws_state::EntropyLighterWsBundle::disabled(),
    };

    let sys_clock = SystemClock;
    let rel_clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(10_000)));
    let jpath = std::env::temp_dir().join(format!("aleph-el-wire-{}.jsonl", uuid::Uuid::new_v4()));
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let mut active_reservations = HashMap::new();
    let mut engine = SequentialBasisEngine::new(cfg, constraints, 120_003, 1).unwrap();
    let gateway = LiveVenueGateway::http_only(
        VenueId::ENTROPY,
        sys_clock,
        Arc::new(ParityGatewayBackend {
            venue_id: VenueId::ENTROPY,
            clock: sys_clock,
        }),
    )
    .unwrap();
    let mut watermark_guard = VenuePositionWatermarkGuard::default();
    let mut ctx = LiveExecCtx {
        owned: Default::default(),
        handles: &handles,
        lighter_trading: &lt_trading,
        journal: &mut journal,
        engine: &mut engine,
        gateway: &gateway,
        exposure_ledger: &ledger,
        active_reservations: &mut active_reservations,
        watermark_guard: &mut watermark_guard,
        started_mono_ns: rel_clock.now_monotonic_ns().0,
        clock: &sys_clock,
    };

    // Shared account safety applies before journal reservation or either venue call.
    for leg in [SequentialLeg::Entropy, SequentialLeg::Lighter] {
        for (time_in_force, reason) in [
            (OmsTimeInForce::Alo, "DmsInvalid"),
            (OmsTimeInForce::Fok, "unsupported Entropy"),
            (OmsTimeInForce::Gtt, "unsupported Entropy"),
        ] {
            let blocked = execute_live_leg(
                &mut ctx,
                &LiveLegOrder {
                    leg,
                    client_id: "0x00000000000000000000000000000001",
                    is_buy: true,
                    qty: d("1.0"),
                    limit_price: d("100.0"),
                    ref_px: d("100.0"),
                    reduce_only: false,
                    intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                    time_in_force,
                    now_ms: 9_999,
                    daily_loss_breached: false,
                },
            )
            .await
            .unwrap_err();
            assert!(blocked.to_string().contains(reason), "{blocked:#}");
        }
    }
    // P0-2: Fat-finger low limit price ($1) must be valued at conservative ref_px ($600),
    // blocking entries whose true projected notional ($6,000) exceeds the $5,000 cap,
    // and malformed negative ref_px must fail closed to +inf (never 0.0).
    for leg in [SequentialLeg::Entropy, SequentialLeg::Lighter] {
        for bad_ref_px in [d("600.0"), d("-1.0")] {
            let blocked = execute_live_leg(
                &mut ctx,
                &LiveLegOrder {
                    leg,
                    client_id: "0x00000000000000000000000000000002",
                    is_buy: true,
                    qty: d("10.0"),
                    limit_price: d("1.0"),
                    ref_px: bad_ref_px,
                    reduce_only: false,
                    intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                    time_in_force: OmsTimeInForce::Ioc,
                    now_ms: 9_999,
                    daily_loss_breached: false,
                },
            )
            .await
            .unwrap_err();
            assert!(
                blocked.to_string().contains("ExposureCapExceeded"),
                "expected ExposureCapExceeded for leg={leg:?} ref_px={bad_ref_px}, got: {blocked:#}"
            );
        }
    }
    assert!(ctx.active_reservations.is_empty());
    assert!(hl_seen.lock().unwrap().is_empty());
    // Case 1: Entropy HL buy at 1234.56 (5 sig figs -> 1234.5) and qty 1.239 (sz_decimals=2 -> 1.23).
    let hl_buy_cid = "0x00000000000000000000000000000101";
    execute_live_leg(
        &mut ctx,
        &LiveLegOrder {
            leg: SequentialLeg::Entropy,
            client_id: hl_buy_cid,
            is_buy: true,
            qty: d("1.239"),
            limit_price: d("1234.56"),
            ref_px: d("1234.56"),
            reduce_only: false,
            intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
            time_in_force: OmsTimeInForce::Ioc,
            now_ms: 10_000,
            daily_loss_breached: false,
        },
    )
    .await
    .unwrap();

    // Case 2: Entropy HL sell at 1234.51 (5 sig figs ceil -> 1234.6) and reduce_only=true. A protective ALO exit is admissible.
    let hl_sell_cid = "0x00000000000000000000000000000102";
    execute_live_leg(
        &mut ctx,
        &LiveLegOrder {
            leg: SequentialLeg::Entropy,
            client_id: hl_sell_cid,
            is_buy: false,
            qty: d("1.239"),
            limit_price: d("1234.51"),
            // P0-2: Even when ref_px values exposure above the $5,000 cap, ReduceOnlyExit stays exempt.
            ref_px: d("10000.0"),
            reduce_only: true,
            intent_kind: ExecutionIntentKind::ReduceOnlyExit,
            time_in_force: OmsTimeInForce::Alo,
            now_ms: 10_010,
            daily_loss_breached: true,
        },
    )
    .await
    .unwrap();

    // Case 3: Lighter buy at 100.129 / 1.009 (tick=0.01 floor -> 100.12, lot=0.01 floor -> 1.00).
    let (lt_filled, lt_px, _, _) = execute_live_leg(
        &mut ctx,
        &LiveLegOrder {
            leg: SequentialLeg::Lighter,
            client_id: "el-wire-lt-buy",
            is_buy: true,
            qty: d("1.009"),
            limit_price: d("100.129"),
            ref_px: d("100.129"),
            reduce_only: false,
            intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
            time_in_force: OmsTimeInForce::Ioc,
            now_ms: 10_020,
            daily_loss_breached: false,
        },
    )
    .await
    .unwrap();
    // The next IOC has a different COI. Its submit is acknowledged, but the mock
    // history still only proves the first order. Its acknowledgement must survive
    // the failed terminal reconciliation.
    let err = execute_live_leg(
        &mut ctx,
        &LiveLegOrder {
            leg: SequentialLeg::Lighter,
            client_id: "missing-terminal",
            is_buy: true,
            qty: d("1"),
            limit_price: d("100.12"),
            ref_px: d("100.12"),
            reduce_only: false,
            intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
            time_in_force: OmsTimeInForce::Ioc,
            now_ms: 10_030,
            daily_loss_breached: false,
        },
    )
    .await;
    assert!(err.is_err());
    assert!(ctx.active_reservations.contains_key("missing-terminal"));
    assert_eq!(
        gateway
            .latency_histogram()
            .snapshot(aleph_domain::PipelineLatencyStage::WireToAck)
            .count,
        0, // reqwest has no socket-write timestamp for either venue.
    );
    hl_srv.abort();
    lt_srv.abort();
    assert_eq!(lt_filled, d("1.0"));
    assert_eq!(lt_px, d("100.12"));

    let wires = hl_seen.lock().unwrap();
    assert_eq!(wires.len(), 2);
    let hl_buy_wire = &wires[0]["action"]["orders"][0];
    let hl_sell_wire = &wires[1]["action"]["orders"][0];
    assert_eq!(hl_buy_wire["p"].as_str(), Some("1234.5"));
    assert_eq!(hl_buy_wire["s"].as_str(), Some("1.23"));
    assert_eq!(hl_buy_wire["r"].as_bool(), Some(false));
    assert_eq!(hl_buy_wire["t"]["limit"]["tif"], "Ioc");
    assert_eq!(hl_sell_wire["t"]["limit"]["tif"], "Alo");
    assert_eq!(hl_sell_wire["p"].as_str(), Some("1234.6"));
    assert_eq!(hl_sell_wire["s"].as_str(), Some("1.23"));
    assert_eq!(hl_sell_wire["r"].as_bool(), Some(true));

    let raw = std::fs::read_to_string(&jpath).unwrap();
    let _ = std::fs::remove_file(&jpath);
    let records: Vec<ExecutionJournalRecord> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(!raw.contains("0x00000000000000000000000000000001"));
    for (cid, exp_px, exp_qty) in [
        (hl_buy_cid, d("1234.5"), d("1.23")),
        (hl_sell_cid, d("1234.6"), d("1.23")),
        ("el-wire-lt-buy", d("100.12"), d("1.00")),
    ] {
        let (j_qty, j_px) = records
            .iter()
            .find_map(|r| match r {
                ExecutionJournalRecord::IntentPendingCreate {
                    client_id,
                    qty,
                    price,
                    ..
                } if client_id == cid => Some((d(qty), d(price))),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing IntentPendingCreate for {cid}"));
        assert_eq!(j_px, exp_px, "journal price mismatch for {cid}");
        assert_eq!(j_qty, exp_qty, "journal qty mismatch for {cid}");
    }
    assert!(records.iter().any(|r| matches!(
        r,
        ExecutionJournalRecord::IntentAccepted202 {
            client_id,
            status: Some(s),
            ..
        } if client_id == "el-wire-lt-buy" && s.contains("qty=1;price=100.12")
    )));
}
