use super::live_exec::{LiveExecCtx, LiveLegOrder, estimate_leg_fee_usd};
use super::reconcile::{TrackedReservation, handle_entropy_statuses};
use super::reconcile_watermark::{RefreshDecision, VenuePositionWatermarkGuard};
use super::venues::{L1IsolationCheck, LighterMarketDetail, LiveHandles};
use crate::daily_loss::{DailyLossGuard, utc_day_now};
use crate::exchanges::hyperliquid::{
    ExecutionStatus as HlExecutionStatus, HyperliquidInfo, HyperliquidTrading,
    Network as HlNetwork, PerpAsset as HlPerpAsset, PerpMarket as HlPerpMarket, PerpOrder,
    TimeInForce,
};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
use crate::execution::PreTradeRiskPipeline;
use crate::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
use crate::order_tracker::OrderTracker;
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp, LiveVenueGateway};
use crate::strategy::basis_core::{BasisMarketContext, NormalizedLegBook};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialAction, SequentialBasisEngine, SequentialBooksInput,
    SequentialLeg, SequentialLegConstraints, SequentialLegTerminalInput, SessionBandParams,
    SessionBandsConfig, ShortfallOutcome,
};
use crate::strategy::track02_allocator::Track02ExtensionsConfig;
use crate::transport::http_rest::RestOutcome;
use aleph_domain::{Clock, SizeLots, SystemClock, VenueId, VenueMarketId};
use aleph_exec::{
    ExecutionIntentKind, ExposureReservationLedger, GatewayError, OmsTimeInForce, ReconcileSnapshot,
};
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn book(source_ms: u64, receipt_ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(source_ms, receipt_ms, d(bid), d("10.0"), d(ask), d("10.0")).unwrap()
}

fn basis_test_cfg() -> EntropyLighterConfig {
    EntropyLighterConfig {
        persist_ms: 0,
        require_reference_oracle_for_entry: false,
        post_trade_refresh_lock: true,
        clip_usd: 50.0,
        max_notional_usd: 200.0,
        canary_max_order_usd: 50.0,
        canary_max_total_notional_usd: 200.0,
        entropy_entry_fee_bps: 3.5,
        entropy_exit_fee_bps: 3.5,
        lighter_entry_fee_bps: 2.0,
        lighter_exit_fee_bps: 2.0,
        session_bands: SessionBandsConfig {
            enabled: false,
            us_rth: SessionBandParams::default(),
            non_rth: SessionBandParams::default(),
        },
        is_telemetry_path: None,
        ..EntropyLighterConfig::default()
    }
}

struct MockGateway;

#[async_trait]
impl LiveGatewayBackend for MockGateway {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        RestOutcome::Rejected {
            status: 501,
            message: "unused".to_owned(),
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

async fn spawn_hl_server(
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

#[test]
fn microsecond_lighter_tx_time_with_now_ms_reconcile_does_not_lock_dual_refresh() {
    let cfg = basis_test_cfg();
    let daily_loss = DailyLossGuard::open(None, 0.05, 500.0, utc_day_now()).unwrap();
    let now_ms = 1_764_800_000_000_u64;
    let lighter_tx_us = 1_764_800_000_000_000_u64; // 1e15 us

    let mut guard = VenuePositionWatermarkGuard::seeded(now_ms - 500, lighter_tx_us);
    assert_eq!(
        guard.accept_refresh_with_positions(
            now_ms,
            Some(Decimal::ZERO),
            Some(lighter_tx_us + 100_000),
            false,
        ),
        RefreshDecision::Accept {
            entropy_ms: now_ms,
            lighter_tx_time: lighter_tx_us + 100_000,
        }
    );

    // Passing local `now_ms` keeps `last_trade_{primary,hedge}_rx_ms` in millisecond units.
    let mut engine =
        SequentialBasisEngine::new(cfg.clone(), SequentialLegConstraints::default(), 120_001, 1)
            .unwrap();
    engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, now_ms, now_ms, now_ms);

    let e_book = book(now_ms + 100, now_ms + 100, "99.99", "100.00");
    let l_book = book(now_ms + 100, now_ms + 100, "100.25", "100.26");
    let act = engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: now_ms + 100,
            mono_ns: (now_ms + 100) * 1_000_000,
            entropy_book: &e_book,
            lighter_book: &l_book,
            daily_loss: &daily_loss,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    );
    assert!(
        matches!(act, SequentialAction::DispatchLeg1 { .. }),
        "expected DispatchLeg1 with now_ms reconcile, got {act:?}"
    );

    // Regression proof: poisoning `reconcile_positions` with microsecond `lighter_tx_us` locks dual_refresh.
    let mut poisoned =
        SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1).unwrap();
    poisoned.reconcile_positions(
        Decimal::ZERO,
        Decimal::ZERO,
        now_ms,
        lighter_tx_us + 100_000,
        now_ms,
    );
    let blocked = poisoned.on_books_with_context(
        SequentialBooksInput {
            now_ms: now_ms + 100,
            mono_ns: (now_ms + 100) * 1_000_000,
            entropy_book: &e_book,
            lighter_book: &l_book,
            daily_loss: &daily_loss,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    );
    assert!(
        matches!(blocked, SequentialAction::Hold { .. }),
        "microsecond rx_ms should lock dual_refresh_ok, got {blocked:?}"
    );
}

#[test]
fn ntp_skew_ahead_of_hl_uses_venue_clock_for_unverified_fill_watermark() {
    let hl_initial_ms = 1_700_000_000_000_u64;
    let lighter_initial_tx = 1_700_000_000_000_000_u64;
    // Simulate local NTP clock +30s ahead of HL server time; seeded guard must ignore local NTP.
    let mut guard = VenuePositionWatermarkGuard::seeded(hl_initial_ms, lighter_initial_tx);

    assert_eq!(
        guard.accept_refresh_with_positions(
            hl_initial_ms + 500,
            Some(Decimal::ZERO),
            Some(lighter_initial_tx),
            false,
        ),
        RefreshDecision::Accept {
            entropy_ms: hl_initial_ms + 500,
            lighter_tx_time: lighter_initial_tx,
        }
    );

    guard.record_unverified_entropy_fill_at_venue_clock(d("1.0"));
    assert!(matches!(
        guard.accept_refresh_with_positions(
            hl_initial_ms + 600,
            Some(Decimal::ZERO),
            Some(lighter_initial_tx),
            false,
        ),
        RefreshDecision::RejectUnverifiedEntropyFill {
            snapshot_ms,
            since_ms,
            ..
        } if snapshot_ms == hl_initial_ms + 600 && since_ms == hl_initial_ms + 500
    ));
    assert_eq!(
        guard.accept_refresh_with_positions(
            hl_initial_ms + 700,
            Some(d("1.0")),
            Some(lighter_initial_tx),
            false,
        ),
        RefreshDecision::Accept {
            entropy_ms: hl_initial_ms + 700,
            lighter_tx_time: lighter_initial_tx,
        }
    );
}

#[tokio::test]
async fn resting_alo_fill_reports_its_limit_while_unknown_ioc_price_stays_unverified() {
    let mut cfg = basis_test_cfg();
    cfg.entropy_maker_fee_bps = Some(0.30);
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        ..Track02ExtensionsConfig::default()
    });
    let cloid = crate::execution::types::HyperliquidCloid::format(1, 9).to_string();
    let cloid_srv = cloid.clone();
    let hl_coin = cfg.hl_coin.clone();
    let asset_id = 100_000;
    let cancel_seen = Arc::new(AtomicBool::new(false));
    let cancel_seen_srv = Arc::clone(&cancel_seen);
    let (hl_url, hl_srv) = spawn_hl_server(move |ep, body| {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        let response = match (ep, v["type"].as_str()) {
            ("/exchange", _) => {
                assert_eq!(v["action"]["type"], "cancelByCloid");
                assert_eq!(v["action"]["f"], true);
                assert_eq!(
                    v["action"]["cancels"],
                    json!([{ "asset": asset_id, "cloid": cloid_srv }])
                );
                assert!(!cancel_seen_srv.swap(true, Ordering::Relaxed));
                json!({
                    "status": "ok",
                    "response": {"type": "cancel", "data": {"statuses": [{"error": "Order already filled"}]}}
                })
            }
            ("/info", Some("openOrders" | "frontendOpenOrders")) => {
                // Keep the order resting until cancel so runner scheduling cannot select the test branch.
                if cancel_seen_srv.load(Ordering::Relaxed) {
                    json!([])
                } else {
                    json!([{"coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "0.5",
                           "oid": 9001, "timestamp": 10_000, "cloid": cloid_srv, "origSz": "0.5"}])
                }
            }
            ("/info", Some("orderStatus")) => {
                assert!(cancel_seen_srv.load(Ordering::Relaxed));
                json!({
                    "status": "order",
                    "order": {
                        "order": {
                            "coin": hl_coin, "side": "B", "limitPx": "100.0", "sz": "0.0",
                            "oid": 9001, "timestamp": 10_000, "cloid": cloid_srv, "origSz": "0.5"
                        },
                        "status": "filled",
                        "statusTimestamp": 10_020
                    }
                })
            }
            ("/info", Some("clearinghouseState")) => {
                assert!(cancel_seen_srv.load(Ordering::Relaxed));
                json!({
                    "marginSummary": {"accountValue": "1000", "totalNtlPos": "0", "totalMarginUsed": "0"},
                    "assetPositions": [{"position": {"coin": hl_coin, "szi": "0.5", "unrealizedPnl": "0"}}],
                    "withdrawable": "1000",
                    "time": 10_030
                })
            }
            _ => panic!("unexpected mock endpoint or operation"),
        };
        (200, "OK", response.to_string())
    })
    .await;

    let hl_info = HyperliquidInfo::new(HlNetwork::Testnet)
        .unwrap()
        .with_test_url(hl_url);
    let hl_market = HlPerpMarket {
        asset_id,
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
        hl_initial_time_ms: 10_000,
        hl_info: hl_info.clone(),
        hl_trading: HyperliquidTrading::unsigned_for_test(hl_info),
        hl_market,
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
    let lt_trading =
        LighterTrading::mock_multi_lane_test_client("http://127.0.0.1:9", 1, 7, None, None);
    let sys_clock = SystemClock;
    let jpath = std::env::temp_dir().join(format!("aleph-alo-fee-{}.jsonl", uuid::Uuid::new_v4()));
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let mut engine =
        SequentialBasisEngine::new(cfg.clone(), SequentialLegConstraints::default(), 120_001, 1)
            .unwrap();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let _ = PreTradeRiskPipeline::new(1_000.0).unwrap();
    let gateway =
        LiveVenueGateway::http_only(VenueId::ENTROPY, sys_clock, Arc::new(MockGateway)).unwrap();
    let mut active_res: HashMap<String, TrackedReservation> = HashMap::new();
    let mut wm_guard = VenuePositionWatermarkGuard::seeded(10_000, 10_000);
    let mut ctx = LiveExecCtx {
        owned: Default::default(),
        handles: &handles,
        lighter_trading: &lt_trading,
        journal: &mut journal,
        engine: &mut engine,
        gateway: &gateway,
        exposure_ledger: &ledger,
        active_reservations: &mut active_res,
        watermark_guard: &mut wm_guard,
        started_mono_ns: sys_clock.now_monotonic_ns().0,
        clock: &sys_clock,
    };
    let order_req = LiveLegOrder {
        leg: SequentialLeg::Entropy,
        client_id: &cloid,
        is_buy: true,
        qty: d("0.5"),
        limit_price: d("100.0"),
        ref_px: d("100.0"),
        reduce_only: false,
        intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
        time_in_force: OmsTimeInForce::Alo,
        now_ms: 10_010,
        daily_loss_breached: false,
    };
    let perp_order = PerpOrder {
        is_buy: true,
        limit_price: d("100.0"),
        size: d("0.5"),
        reduce_only: false,
        time_in_force: TimeInForce::Alo,
        client_order_id: Some(cloid.clone()),
    };
    let overfill = HlExecutionStatus::Filled {
        order_id: 9001,
        total_size: d("0.6"),
        average_price: d("100"),
    };
    for invalid in [
        vec![overfill],
        vec![HlExecutionStatus::Canceled, HlExecutionStatus::Canceled],
    ] {
        assert!(
            handle_entropy_statuses(
                &mut ctx,
                &order_req,
                &perp_order,
                Decimal::ZERO,
                invalid,
                None
            )
            .await
            .is_err()
        );
    }
    let (alo_filled, alo_avg_px, alo_oid, alo_label) = handle_entropy_statuses(
        &mut ctx,
        &order_req,
        &perp_order,
        Decimal::ZERO,
        vec![HlExecutionStatus::Resting { order_id: 9001 }],
        None,
    )
    .await
    .unwrap();
    assert!(cancel_seen.load(Ordering::Relaxed));
    hl_srv.abort();
    let last = std::fs::read_to_string(&jpath).unwrap();
    let terminal: ExecutionJournalRecord =
        serde_json::from_str(last.lines().last().unwrap()).unwrap();
    assert!(matches!(
        terminal,
        ExecutionJournalRecord::IntentTerminal {
            avg_price: None,
            status,
            ..
        } if status == "resting_canceled"
    ));
    let _ = std::fs::remove_file(&jpath);

    assert_eq!(alo_filled, d("0.5"));
    // Post-only fills execute at the resting limit; the journal above still records no price.
    assert_eq!(alo_avg_px, d("100.0"));
    assert_eq!(alo_oid.as_deref(), Some("9001"));
    assert_eq!(alo_label, "resting_canceled");

    let alo_fee = estimate_leg_fee_usd(
        &cfg,
        SequentialLeg::Entropy,
        false,
        OmsTimeInForce::Alo,
        alo_filled,
        alo_avg_px,
    );
    assert!(
        (alo_fee - 0.0015).abs() < 1e-9,
        "expected 0.30 bp maker fee"
    );

    // A known quantity at the post-only limit hedges as a verified pair.
    let daily_loss = DailyLossGuard::open(None, 0.05, 500.0, utc_day_now()).unwrap();
    let e_book = book(20_000, 20_000, "100.00", "100.01");
    let l_book = book(20_000, 20_000, "100.25", "100.26");
    let act1 = engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: 20_000,
            mono_ns: 20_000_000_000,
            entropy_book: &e_book,
            lighter_book: &l_book,
            daily_loss: &daily_loss,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    );
    let c1 = match act1 {
        SequentialAction::DispatchLeg1 {
            client_id,
            limit_price,
            time_in_force: OmsTimeInForce::Alo,
            ..
        } => {
            assert_eq!(limit_price, perp_order.limit_price);
            client_id
        }
        other => panic!("expected DispatchLeg1, got {other:?}"),
    };
    let act2 = engine
        .on_leg1_terminal(SequentialLegTerminalInput {
            now_ms: 20_010,
            mono_ns: 20_010_000_000,
            client_id: &c1,
            venue_order_id: Some("9001"),
            filled_qty: alo_filled,
            avg_fill_px: alo_avg_px,
            fee_usd: alo_fee,
            status_label: &alo_label,
            entropy_book: &e_book,
            lighter_book: &l_book,
            daily_loss: &daily_loss,
        })
        .unwrap();
    let (c2, l2_qty) = match act2 {
        SequentialAction::DispatchLeg2 { client_id, qty, .. } => (client_id, qty),
        other => panic!("expected DispatchLeg2, got {other:?}"),
    };
    let l2_fee = estimate_leg_fee_usd(
        &cfg,
        SequentialLeg::Lighter,
        false,
        OmsTimeInForce::Ioc,
        l2_qty,
        d("100.25"),
    );
    engine
        .on_leg2_terminal(SequentialLegTerminalInput {
            now_ms: 20_020,
            mono_ns: 20_020_000_000,
            client_id: &c2,
            venue_order_id: Some("lt-1"),
            filled_qty: l2_qty,
            avg_fill_px: d("100.25"),
            fee_usd: l2_fee,
            status_label: "filled",
            entropy_book: &e_book,
            lighter_book: &l_book,
            daily_loss: &daily_loss,
        })
        .unwrap();
    let rec_alo = engine.is_records().last().unwrap();
    assert_eq!(rec_alo.outcome, ShortfallOutcome::PairedFilled);
    assert!(!rec_alo.fill_price_unknown);
    assert!(rec_alo.explicit_fees_bps > 0.0);
    let output: serde_json::Value = serde_json::from_str(&rec_alo.to_log_json()).unwrap();
    assert_eq!(output["fee_source"], "configured_rate");
    assert_eq!(output["fee_unknown"], true);
    assert_eq!(output["funding_reconciled"], false);
    let mut legacy = output;
    legacy.as_object_mut().unwrap().remove("fee_source");
    let legacy: crate::strategy::sequential_basis::ImplementationShortfallRecord =
        serde_json::from_value(legacy).unwrap();
    assert!(legacy.fee_source.is_none());

    // Part B: Unknown IOC VWAP (`avg_px = 0`) keeps `PairedFillUnverified` / `fill_price_unknown = true`
    // while using limit_price conservatively in `estimate_leg_fee_usd`.
    let ioc_cfg = basis_test_cfg();
    let mut engine = SequentialBasisEngine::new(
        ioc_cfg.clone(),
        SequentialLegConstraints::default(),
        120_001,
        1,
    )
    .unwrap();
    let e_book2 = book(21_000, 21_000, "99.99", "100.00");
    let l_book2 = book(21_000, 21_000, "100.25", "100.26");
    let act1b = engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: 21_000,
            mono_ns: 21_000_000_000,
            entropy_book: &e_book2,
            lighter_book: &l_book2,
            daily_loss: &daily_loss,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    );
    let (c1b, q1b, lp1b) = match act1b {
        SequentialAction::DispatchLeg1 {
            client_id,
            qty,
            limit_price,
            time_in_force: OmsTimeInForce::Ioc,
            ..
        } => (client_id, qty, limit_price),
        other => panic!("expected DispatchLeg1 #2, got {other:?}"),
    };
    let ioc_unknown_px = Decimal::ZERO;
    let ioc_fee_px = if ioc_unknown_px > Decimal::ZERO {
        ioc_unknown_px
    } else {
        lp1b
    };
    let ioc_fee = estimate_leg_fee_usd(
        &ioc_cfg,
        SequentialLeg::Entropy,
        false,
        OmsTimeInForce::Ioc,
        q1b,
        ioc_fee_px,
    );
    assert!(
        ioc_fee > 0.0,
        "conservative fee fallback must stay non-zero"
    );
    let act2b = engine
        .on_leg1_terminal(SequentialLegTerminalInput {
            now_ms: 21_010,
            mono_ns: 21_010_000_000,
            client_id: &c1b,
            venue_order_id: Some("9002"),
            filled_qty: q1b,
            avg_fill_px: ioc_unknown_px,
            fee_usd: ioc_fee,
            status_label: "resting_filled",
            entropy_book: &e_book2,
            lighter_book: &l_book2,
            daily_loss: &daily_loss,
        })
        .unwrap();
    let c2b = match act2b {
        SequentialAction::DispatchLeg2 { client_id, .. } => client_id,
        other => panic!("expected DispatchLeg2 #2, got {other:?}"),
    };
    let ioc_hedge_vwap = l_book2.bid_px;
    let l2b_fee = estimate_leg_fee_usd(
        &ioc_cfg,
        SequentialLeg::Lighter,
        false,
        OmsTimeInForce::Ioc,
        q1b,
        ioc_hedge_vwap,
    );
    engine
        .on_leg2_terminal(SequentialLegTerminalInput {
            now_ms: 21_020,
            mono_ns: 21_020_000_000,
            client_id: &c2b,
            venue_order_id: Some("lt-2"),
            filled_qty: q1b,
            avg_fill_px: ioc_hedge_vwap,
            fee_usd: l2b_fee,
            status_label: "filled",
            entropy_book: &e_book2,
            lighter_book: &l_book2,
            daily_loss: &daily_loss,
        })
        .unwrap();
    let rec_unk = engine.is_records().last().unwrap();
    assert_eq!(rec_unk.outcome, ShortfallOutcome::PairedFillUnverified);
    assert_eq!(rec_unk.fill_leg1_px, Decimal::ZERO);
    assert!(rec_unk.fill_price_unknown);
    assert!(rec_unk.explicit_fees_bps > 0.0);
}

#[test]
fn live_journals_with_the_same_epoch_allocate_distinct_hyperliquid_cloids() {
    let make = || {
        SequentialBasisEngine::new(
            basis_test_cfg(),
            SequentialLegConstraints::default(),
            120_001,
            1,
        )
        .unwrap()
    };
    let (mut one, mut two) = (make(), make());
    one.use_live_cloid_namespace();
    two.use_live_cloid_namespace();
    let id = |e: &mut SequentialBasisEngine| {
        crate::execution::types::HyperliquidCloid::parse(
            &e.allocate_client_id(SequentialLeg::Entropy),
        )
        .unwrap()
    };
    let (a, b) = (id(&mut one), id(&mut two));
    assert_eq!(a.seq(), b.seq());
    assert_ne!(a.epoch(), b.epoch());
    assert_eq!(a.epoch(), id(&mut one).epoch());
}
