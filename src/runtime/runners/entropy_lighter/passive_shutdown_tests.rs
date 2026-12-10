use super::live_exec::LiveExecCtx;
use super::reconcile::{LegDispatchError, TrackedOrderMeta, settle_dispatched_leg_outcome};
use super::reconcile_watermark::VenuePositionWatermarkGuard;
use super::reconcile_watermark::reconcile_lighter_order_with_budget;
use super::shutdown::{LiveLoopExit, finalize_live_shutdown};
use super::venues::{L1IsolationCheck, LighterMarketDetail, LiveHandles};
use crate::daily_loss::DailyLossGuard;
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
use crate::strategy::basis_core::{BasisMarketContext, NormalizedLegBook};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialAction, SequentialBasisEngine, SequentialBooksInput,
    SequentialLeg, SequentialLegConstraints, SequentialLegTerminalInput, SessionBandsConfig,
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
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

struct TestGatewayBackend {
    venue_id: VenueId,
    clock: SystemClock,
}

#[async_trait]
impl LiveGatewayBackend for TestGatewayBackend {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        RestOutcome::Rejected {
            status: 501,
            message: "test gateway backend".to_owned(),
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

async fn read_http_request(
    reader: &mut BufReader<tokio::net::TcpStream>,
) -> Option<(String, String, String)> {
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
        if let Some(val) = hdr.to_ascii_lowercase().strip_prefix("content-length:") {
            content_len = val.trim().parse().unwrap_or(0);
        }
    }
    let mut body_buf = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body_buf).await.ok()?;
    }
    let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let endpoint = path.split('?').next().unwrap_or("/").to_owned();
    let body = String::from_utf8_lossy(&body_buf).into_owned();
    Some((endpoint, path, body))
}

async fn write_http_json(
    reader: &mut BufReader<tokio::net::TcpStream>,
    status: u16,
    reason: &str,
    body: &str,
) {
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = reader.get_mut().write_all(resp.as_bytes()).await;
    let _ = reader.get_mut().shutdown().await;
}

#[allow(clippy::too_many_arguments)]
async fn spawn_lighter_passive_mock(
    coi: i64,
    order_index: i64,
    terminal_status: &'static str,
    filled_base: &'static str,
    filled_quote: &'static str,
    pos_after: &'static str,
    tx_time: u64,
    cancel_status: u16,
    cancel_body: &'static str,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let cancel_hits = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let ch = Arc::clone(&cancel_hits);
    let dn = Arc::clone(&done);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(stream);
            let Some((endpoint, _path, _body)) = read_http_request(&mut reader).await else {
                continue;
            };
            let (status, reason, body) = match endpoint.as_str() {
                "/api/v1/nextNonce" => (200, "OK", json!({"code": 200, "nonce": 1}).to_string()),
                "/api/v1/sendTx" | "/api/v1/sendTxBatch" => {
                    ch.fetch_add(1, Ordering::AcqRel);
                    dn.store(true, Ordering::Release);
                    let r = if cancel_status == 200 {
                        "OK"
                    } else {
                        "Bad Request"
                    };
                    (cancel_status, r, cancel_body.to_owned())
                }
                "/api/v1/accountActiveOrders" => {
                    let orders = if dn.load(Ordering::Acquire) {
                        Vec::new()
                    } else {
                        vec![json!({
                            "order_index": order_index,
                            "client_order_index": coi,
                            "order_id": order_index.to_string(),
                            "market_index": 0,
                            "owner_account_index": 1,
                            "initial_base_amount": "1.0",
                            "price": "100.0",
                            "nonce": 1,
                            "remaining_base_amount": "1.0",
                            "is_ask": false,
                            "base_size": 100,
                            "base_price": 1000,
                            "filled_base_amount": "0",
                            "filled_quote_amount": "0",
                            "side": "buy",
                            "type": "post_only",
                            "time_in_force": "post_only",
                            "reduce_only": false,
                            "trigger_price": "0",
                            "order_expiry": 0,
                            "status": "open",
                            "trigger_status": "na",
                            "block_height": 1,
                            "timestamp": 10_000,
                            "created_at": 10_000,
                            "updated_at": 10_000
                        })]
                    };
                    (
                        200,
                        "OK",
                        json!({"code": 200, "orders": orders}).to_string(),
                    )
                }
                "/api/v1/accountOrders" => {
                    let orders = if dn.load(Ordering::Acquire) {
                        vec![json!({
                            "client_order_index": coi,
                            "market_index": 0,
                            "owner_account_index": 1,
                            "status": terminal_status,
                            "filled_base_amount": filled_base,
                            "filled_quote_amount": filled_quote,
                            "transaction_time": tx_time
                        })]
                    } else {
                        Vec::new()
                    };
                    (
                        200,
                        "OK",
                        json!({"code": 200, "orders": orders}).to_string(),
                    )
                }
                "/api/v1/account" => {
                    let positions = if dn.load(Ordering::Acquire) && pos_after != "0" {
                        vec![json!({
                            "market_id": 0,
                            "symbol": "ETH",
                            "sign": 1,
                            "position": pos_after,
                            "avg_entry_price": "100.0",
                            "unrealized_pnl": "0",
                            "liquidation_price": "0"
                        })]
                    } else {
                        Vec::new()
                    };
                    (
                        200,
                        "OK",
                        json!({
                            "code": 200,
                            "accounts": [{
                                "index": 1,
                                "positions": positions,
                                "transaction_time": tx_time
                            }]
                        })
                        .to_string(),
                    )
                }
                other => panic!("unexpected Lighter mock endpoint: {other}"),
            };
            write_http_json(&mut reader, status, reason, &body).await;
        }
    });
    (url, cancel_hits, task)
}

async fn spawn_hl_shutdown_mock() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let cancel_hits = Arc::new(AtomicUsize::new(0));
    let ch = Arc::clone(&cancel_hits);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(stream);
            let Some((endpoint, _path, body)) = read_http_request(&mut reader).await else {
                continue;
            };
            let (status, reason, resp_body) = match endpoint.as_str() {
                "/info" => {
                    let val: serde_json::Value = serde_json::from_str(&body).unwrap();
                    match val["type"].as_str().unwrap_or("") {
                        "openOrders" | "frontendOpenOrders" => (200, "OK", "[]".to_owned()),
                        "clearinghouseState" => (
                            200,
                            "OK",
                            json!({
                                "marginSummary": {
                                    "accountValue": "1000",
                                    "totalNtlPos": "0",
                                    "totalMarginUsed": "0"
                                },
                                "assetPositions": [],
                                "withdrawable": "1000",
                                "time": 50_000
                            })
                            .to_string(),
                        ),
                        "orderStatus" => (200, "OK", json!({"status": "unknownOid"}).to_string()),
                        other => panic!("unexpected HL /info query type: {other}"),
                    }
                }
                "/exchange" => {
                    ch.fetch_add(1, Ordering::AcqRel);
                    (
                        200,
                        "OK",
                        json!({"status": "ok", "response": {"type": "default"}}).to_string(),
                    )
                }
                other => panic!("unexpected HL endpoint: {other}"),
            };
            write_http_json(&mut reader, status, reason, &resp_body).await;
        }
    });
    (url, cancel_hits, task)
}

#[tokio::test]
async fn passive_post_only_budget_expiry_cancels_by_order_id_and_processes_only_remaining_qty() {
    let (url, cancel_hits, srv) = spawn_lighter_passive_mock(
        501,
        9501,
        "canceled",
        "0.4",
        "40.00",
        "0.4",
        35_000,
        200,
        r#"{"code":200,"tx_hash":"0xcancel501"}"#,
    )
    .await;
    let mut trading = LighterTrading::mock_multi_lane_test_client(&url, 1, 7, None, None);
    trading.test_auth_token = Some("fixture-read-auth");

    let confirmed = reconcile_lighter_order_with_budget(
        &trading,
        "cl-501",
        501,
        true,
        Decimal::ZERO,
        d("1.0"),
        Some(Duration::from_millis(80)),
    )
    .await
    .unwrap();
    srv.abort();

    assert_eq!(cancel_hits.load(Ordering::Acquire), 1);
    assert_eq!(confirmed.filled_qty, d("0.4"));
    assert_eq!(confirmed.avg_fill_px, Some(d("100")));
    assert_eq!(confirmed.status, "canceled");

    let cfg = EntropyLighterConfig {
        persist_ms: 0,
        require_reference_oracle_for_entry: false,
        entry_bp: 5.0,
        clip_usd: 110.0,
        max_notional_usd: 200.0,
        canary_max_order_usd: 110.0,
        canary_max_total_notional_usd: 200.0,
        session_bands: SessionBandsConfig {
            enabled: false,
            ..SessionBandsConfig::default()
        },
        ..EntropyLighterConfig::default()
    };
    let mut engine =
        SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();
    let e_good =
        NormalizedLegBook::from_l1(1_010, 1_010, d("99.99"), d("2.0"), d("100.00"), d("2.0"))
            .unwrap();
    let l_good =
        NormalizedLegBook::from_l1(1_010, 1_010, d("100.15"), d("2.0"), d("100.16"), d("2.0"))
            .unwrap();
    let (cid1, qty1) = match engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: 1_010,
            mono_ns: 2_000_000,
            entropy_book: &e_good,
            lighter_book: &l_good,
            daily_loss: &guard,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    ) {
        SequentialAction::DispatchLeg1 { client_id, qty, .. } => (client_id, qty),
        other => panic!("expected DispatchLeg1, got {other:?}"),
    };
    assert_eq!(qty1, d("1.0"));
    let cid2 = match engine
        .on_leg1_terminal(SequentialLegTerminalInput {
            now_ms: 1_020,
            mono_ns: 3_000_000,
            client_id: &cid1,
            venue_order_id: Some("hl-1"),
            filled_qty: qty1,
            avg_fill_px: d("100.00"),
            fee_usd: 0.02,
            status_label: "filled",
            entropy_book: &e_good,
            lighter_book: &l_good,
            daily_loss: &guard,
        })
        .unwrap()
    {
        SequentialAction::DispatchLeg2 { client_id, .. } => client_id,
        other => panic!("expected DispatchLeg2, got {other:?}"),
    };
    let e_u = NormalizedLegBook::from_l1(1_125, 1_125, d("99.99"), d("2.0"), d("100.00"), d("2.0"))
        .unwrap();
    let l_u =
        NormalizedLegBook::from_l1(1_125, 1_125, d("100.15"), d("2.0"), d("100.16"), d("2.0"))
            .unwrap();
    let unwind_cid = match engine
        .on_leg2_terminal(SequentialLegTerminalInput {
            now_ms: 1_125,
            mono_ns: 4_000_000,
            client_id: &cid2,
            venue_order_id: Some("lt-0"),
            filled_qty: Decimal::ZERO,
            avg_fill_px: Decimal::ZERO,
            fee_usd: 0.0,
            status_label: "canceled",
            entropy_book: &e_u,
            lighter_book: &l_u,
            daily_loss: &guard,
        })
        .unwrap()
    {
        SequentialAction::DispatchOrphanUnwind { client_id, qty, .. } => {
            assert_eq!(qty, d("1.0"));
            client_id
        }
        other => panic!("expected DispatchOrphanUnwind, got {other:?}"),
    };
    match engine
        .on_orphan_unwind_terminal(SequentialLegTerminalInput {
            now_ms: 1_130,
            mono_ns: 5_000_000,
            client_id: &unwind_cid,
            venue_order_id: Some("lt-9501"),
            filled_qty: confirmed.filled_qty,
            avg_fill_px: confirmed.avg_fill_px.unwrap(),
            fee_usd: 0.0,
            status_label: &confirmed.status,
            entropy_book: &e_u,
            lighter_book: &l_u,
            daily_loss: &guard,
        })
        .unwrap()
    {
        SequentialAction::DispatchOrphanUnwind { qty, .. } => {
            assert_eq!(qty, d("0.6"));
        }
        other => panic!("expected remaining 0.6 orphan unwind dispatch, got {other:?}"),
    }
}

#[tokio::test]
async fn passive_budget_expiry_cancel_vs_late_fill_race_converges_from_terminal_watermark() {
    let (url, cancel_hits, srv) = spawn_lighter_passive_mock(
        502,
        9502,
        "filled",
        "1.0",
        "99.90",
        "1.0",
        36_000,
        400,
        r#"{"code":400,"message":"order already filled"}"#,
    )
    .await;
    let mut trading = LighterTrading::mock_multi_lane_test_client(&url, 1, 7, None, None);
    trading.test_auth_token = Some("fixture-read-auth");

    let confirmed = reconcile_lighter_order_with_budget(
        &trading,
        "cl-502",
        502,
        true,
        Decimal::ZERO,
        d("1.0"),
        Some(Duration::from_millis(40)),
    )
    .await
    .unwrap();
    srv.abort();

    assert!(cancel_hits.load(Ordering::Acquire) >= 1);
    assert_eq!(confirmed.filled_qty, d("1.0"));
    assert_eq!(confirmed.avg_fill_px, Some(d("99.9")));
    assert_eq!(confirmed.status, "filled");
}

async fn run_shutdown_case(
    exit_reason: LiveLoopExit,
    foreign_lighter_order: bool,
) -> (Vec<ExecutionJournalRecord>, bool) {
    let (lt_url, lt_cancel_hits, lt_srv) = spawn_lighter_passive_mock(
        if foreign_lighter_order { 702 } else { 701 },
        9701,
        "canceled",
        "0",
        "0",
        "0",
        50_000,
        200,
        r#"{"code":200,"tx_hash":["0xcancelall"]}"#,
    )
    .await;
    let (hl_url, hl_cancel_hits, hl_srv) = spawn_hl_shutdown_mock().await;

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

    let cfg = EntropyLighterConfig::default();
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

    let sys_clock = SystemClock;
    let rel_clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
    let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let jpath = std::env::temp_dir().join(format!("aleph-el-ps-{}.jsonl", uuid::Uuid::new_v4()));
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let mut active_reservations = HashMap::new();

    let res = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: "lt-701".into(),
            venue_id: SequentialLeg::Lighter.venue_id(),
            market_id: VenueMarketId(0),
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
            SequentialLeg::Lighter.as_str(),
            JournalNs(1_000_000_000),
            Some("sequential_alo"),
        )
        .unwrap()
        .into_dispatched(rel_clock.now_monotonic_ns());
    let _ = settle_dispatched_leg_outcome::<()>(
        disp,
        Err(LegDispatchError::Uncertain {
            err: anyhow::anyhow!("passive cancel pending"),
            meta: Box::new(TrackedOrderMeta {
                leg: SequentialLeg::Lighter,
                client_id: "lt-701".to_owned(),
                is_buy: true,
                qty: d("1.0"),
                limit_price: d("100.0"),
                sent_at_ms: 10_000,
                before_pos: Decimal::ZERO,
                hl_oid: None,
                lighter_coi: Some(701),
                expires_after_ms: None,
            }),
        }),
        &mut active_reservations,
    );
    assert_eq!(ledger.reserved_lots(), SizeLots::new(10));

    let mut engine =
        SequentialBasisEngine::new(cfg.clone(), SequentialLegConstraints::default(), 120_002, 1)
            .unwrap();
    let gateway = LiveVenueGateway::http_only(
        VenueId::ENTROPY,
        sys_clock,
        Arc::new(TestGatewayBackend {
            venue_id: VenueId::ENTROPY,
            clock: sys_clock,
        }),
    )
    .unwrap();
    let mut watermark_guard = VenuePositionWatermarkGuard::default();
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
        watermark_guard: &mut watermark_guard,
        started_mono_ns: rel_clock.now_monotonic_ns().0,
        clock: &sys_clock,
    };

    let res = finalize_live_shutdown(
        &mut shm_feed,
        &mut ctx,
        &cfg,
        None,
        &hl_market,
        1,
        exit_reason,
    )
    .await;
    lt_srv.abort();
    hl_srv.abort();

    assert_eq!(hl_cancel_hits.load(Ordering::Acquire), 0);
    if foreign_lighter_order {
        assert_eq!(lt_cancel_hits.load(Ordering::Acquire), 0);
        assert!(!active_reservations.is_empty());
        assert!(ledger.reserved_lots() > SizeLots::ZERO);
    } else {
        assert_eq!(lt_cancel_hits.load(Ordering::Acquire), 1);
        assert!(active_reservations.is_empty());
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);
    }

    let raw = std::fs::read_to_string(&jpath).unwrap();
    let _ = std::fs::remove_file(&jpath);
    let records = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<ExecutionJournalRecord>(l).unwrap())
        .collect();
    (records, res.is_ok())
}

#[tokio::test]
async fn unified_shutdown_cancels_and_settles_across_signal_kill_switch_and_abnormal_exit() {
    let (sig_records, sig_ok) = run_shutdown_case(LiveLoopExit::SignalShutdown, false).await;
    assert!(sig_ok);
    assert!(matches!(
        sig_records.last(),
        Some(ExecutionJournalRecord::CleanShutdown { .. })
    ));

    let (ks_records, ks_ok) = run_shutdown_case(
        LiveLoopExit::KillSwitch(PathBuf::from("/tmp/kill_switch_test")),
        false,
    )
    .await;
    assert!(!ks_ok);
    assert!(matches!(
        ks_records.last(),
        Some(ExecutionJournalRecord::ShutdownUnverified {
            unresolved_count: 0,
            ..
        })
    ));

    let (err_records, err_ok) =
        run_shutdown_case(LiveLoopExit::AbnormalError(anyhow::anyhow!("boom")), false).await;
    assert!(!err_ok);
    assert!(matches!(
        err_records.last(),
        Some(ExecutionJournalRecord::ShutdownUnverified {
            unresolved_count: 0,
            reason,
            ..
        }) if reason.contains("boom")
    ));
}

#[tokio::test]
async fn foreign_lighter_open_order_is_untouched_and_missing_owned_proof_blocks_restart() {
    let (records, clean) = run_shutdown_case(LiveLoopExit::SignalShutdown, true).await;
    assert!(!clean);
    assert!(matches!(
        records.last(),
        Some(ExecutionJournalRecord::ShutdownUnverified { .. })
    ));
}

#[tokio::test]
async fn w6_1_ws_unready_rest_fallback_cancels_resting_passive_order() {
    use super::ws_state::EntropyLighterWsBundle;
    use crate::exchanges::lighter::ws_session::LighterWsSession;
    use tokio::sync::{Mutex as AsyncMutex, mpsc};

    let (lt_url, cancel_hits, lt_srv) = spawn_lighter_passive_mock(
        555,
        888,
        "canceled",
        "0",
        "0",
        "0",
        50_000,
        200,
        r#"{"code":200,"tx_hash":"0xcancel"}"#,
    )
    .await;
    let mut lt = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
    lt.test_auth_token = Some("fixture-read-auth");

    let ((_exec_tx, exec_rx), (_priv_tx, priv_rx)) = (mpsc::channel(1), mpsc::channel(8));
    let mut bundle = EntropyLighterWsBundle::disabled();
    let session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        1,
        0,
        None,
        priv_rx,
        None,
        exec_rx,
        Arc::clone(&bundle.waf_breaker),
    );
    bundle.lighter_ws = Some(Arc::new(AsyncMutex::new(session)));

    let conf = bundle
        .reconcile_lighter_order_ws_or_rest(
            &lt,
            "c555",
            555,
            true,
            Decimal::ZERO,
            Decimal::ONE,
            Some(Duration::from_millis(5)),
            &SystemClock,
        )
        .await
        .expect("unready WS REST fallback must cancel resting passive order");
    lt_srv.abort();
    assert!(cancel_hits.load(Ordering::Acquire) >= 1);
    assert!(conf.filled_qty.is_zero());
}
