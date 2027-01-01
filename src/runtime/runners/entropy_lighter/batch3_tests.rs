use super::reconcile::{
    LegDispatchError, TrackedOrderMeta, TrackedReservation, settle_dispatched_leg_outcome,
    settle_shutdown_reservations_from_evidence_with_px,
};
use super::reconcile_watermark::{
    RefreshDecision, VenuePositionWatermarkGuard, lighter_order_avg_fill_price,
    verify_lighter_order_terminal_detail,
};
use crate::daily_loss::DailyLossGuard;
use crate::exchange::{OrderParams, OrderType, Side};
use crate::exchanges::lighter::trading::pre_send::PlaceOrderPreSendError;
use crate::exchanges::lighter::trading::recovery::HistoricalOrder;
use crate::exchanges::lighter::trading::{LighterTrading, OrderDetail, PositionEvidence};
use crate::execution::PreTradeRiskPipeline;
use crate::execution::journal::ExecutionJournal;
use crate::execution::types::JournalNs;
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent,
};
use crate::strategy::basis_core::{BasisMarketContext, NormalizedLegBook};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialAction, SequentialBasisEngine, SequentialBooksInput,
    SequentialLeg, SequentialLegConstraints, SequentialLegTerminalInput, SessionBandsConfig,
};
use aleph_domain::{
    Bps, Clock, LatencyStage, LatencyTrace, PriceTicks, SizeLots, SystemClock, VenueMarketId,
};
use aleph_exec::{ExecutionIntentKind, ExposureReservationLedger, OmsSide, OmsTimeInForce};
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn lt_active(coi: i64) -> OrderDetail {
    OrderDetail {
        order_index: coi,
        client_order_index: coi,
        order_id: coi.to_string(),
        market_index: 0,
        owner_account_index: 0,
        initial_base_amount: "1.0".into(),
        price: "100.0".into(),
        nonce: 1,
        remaining_base_amount: "1.0".into(),
        is_ask: false,
        base_size: 100,
        base_price: 1000,
        filled_base_amount: "0".into(),
        filled_quote_amount: "0".into(),
        side: "buy".into(),
        order_type: "limit".into(),
        time_in_force: "ioc".into(),
        reduce_only: false,
        trigger_price: "0".into(),
        order_expiry: 0,
        status: "open".into(),
        trigger_status: "na".into(),
        block_height: 1,
        timestamp: 10_000,
        created_at: 10_000,
        updated_at: 10_000,
    }
}

fn mk_disp(
    cid: &str,
    leg: SequentialLeg,
    lots: u64,
    r: &mut PreTradeRiskPipeline,
    j: &mut ExecutionJournal,
    ledger: &Arc<ExposureReservationLedger>,
    clock: &RelativeMonotonicClock<'_, SystemClock>,
) -> aleph_exec::DispatchedOrder {
    let res = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: cid.into(),
            venue_id: leg.venue_id(),
            market_id: VenueMarketId(7),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: false,
            price_ticks: PriceTicks::new(10_000),
            lots: SizeLots::new(lots),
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
        r,
        ledger,
        clock,
    )
    .unwrap();
    res.journal_with_kind(
        j,
        leg.as_str(),
        JournalNs(1_000_000_000),
        Some("sequential_ioc"),
    )
    .unwrap()
    .into_dispatched(clock.now_monotonic_ns())
}

fn mk_meta(
    cid: &str,
    leg: SequentialLeg,
    qty: &str,
    before_pos: &str,
    hl_oid: Option<u64>,
    lighter_coi: Option<i64>,
) -> TrackedOrderMeta {
    TrackedOrderMeta {
        leg,
        client_id: cid.into(),
        is_buy: true,
        qty: d(qty),
        limit_price: d("100.0"),
        sent_at_ms: 10_000,
        before_pos: d(before_pos),
        hl_oid,
        lighter_coi,
        expires_after_ms: None,
    }
}

async fn spawn_mock_send_server(
    send_status: u16,
    send_body: &'static str,
) -> (
    String,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let nonce_hits = Arc::new(AtomicUsize::new(0));
    let send_hits = Arc::new(AtomicUsize::new(0));
    let nh = Arc::clone(&nonce_hits);
    let sh = Arc::clone(&send_hits);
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
            if content_len > 0 {
                let mut body_buf = vec![0u8; content_len];
                reader.read_exact(&mut body_buf).await.unwrap();
            }
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            let endpoint = path.split('?').next().unwrap_or("/");
            let (status, reason, body) = match endpoint {
                "/api/v1/nextNonce" => {
                    nh.fetch_add(1, Ordering::AcqRel);
                    (200, "OK", json!({"nonce": 7}).to_string())
                }
                "/api/v1/sendTx" => {
                    sh.fetch_add(1, Ordering::AcqRel);
                    let r = if send_status == 200 {
                        "OK"
                    } else {
                        "Internal Server Error"
                    };
                    (send_status, r, send_body.to_owned())
                }
                other => panic!("unexpected endpoint queried: {other}"),
            };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            let _ = reader.get_mut().shutdown().await;
        }
    });
    (url, nonce_hits, send_hits, task)
}

fn lt_pos(pos: &str, tx_time: Option<u64>) -> PositionEvidence {
    let now = Instant::now();
    PositionEvidence {
        account_index: 0,
        market_id: 0,
        position: d(pos),
        transaction_time: tx_time,
        requested_at: now,
        received_at: now,
    }
}

fn lt_hist_q(
    coi: i64,
    status: &str,
    filled_base: &str,
    filled_quote: Option<&str>,
    tx_time: u64,
) -> HistoricalOrder {
    HistoricalOrder {
        client_order_index: coi,
        market_index: 0,
        owner_account_index: 0,
        status: status.into(),
        filled_base_amount: d(filled_base),
        filled_quote_amount: filled_quote.map(d),
        transaction_time: tx_time,
    }
}

fn sample_order() -> OrderParams {
    OrderParams {
        side: Side::Buy,
        size: 1.0,
        price: 100.0,
        order_type: OrderType::Ioc,
        reduce_only: false,
    }
}

#[tokio::test]
async fn pre_send_hook_failure_aborts_before_wire_send_with_zero_http_traffic() {
    let (url, nonce_hits, send_hits, srv) =
        spawn_mock_send_server(200, r#"{"code":200,"tx_hash":"0xok"}"#).await;
    let trading = LighterTrading::mock_multi_lane_test_client(&url, 0, 7, None, None);
    let mut trace = LatencyTrace::new();
    let err = trading
        .place_order_with_trace(
            sample_order(),
            |id| {
                assert!(id.client_order_index > 0);
                anyhow::bail!("journal sync failed before wire send")
            },
            Some(&mut trace),
        )
        .await
        .unwrap_err();
    srv.abort();
    assert_ne!(trace.get(LatencyStage::Signed), 0);
    assert_eq!(trace.get(LatencyStage::WireSent), 0);
    assert_eq!(trace.get(LatencyStage::VenueAck), 0);
    assert!(matches!(err, PlaceOrderPreSendError::PreSubmit(_)));
    assert_eq!(nonce_hits.load(Ordering::Acquire), 1);
    assert_eq!(send_hits.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn lighter_transport_stages_bracket_journal_and_verified_submit_reply() {
    for (status, body) in [
        (200, r#"{"code":200,"tx_hash":"0xok"}"#),
        (500, r#"{"code":500,"message":"gateway timeout"}"#),
    ] {
        let (url, _, sends, server) = spawn_mock_send_server(status, body).await;
        let trading = LighterTrading::mock_multi_lane_test_client(&url, 0, 7, None, None);
        let mut trace = LatencyTrace::new();
        let mut journal_at = 0;
        let result = trading
            .place_order_with_trace(
                sample_order(),
                |_| {
                    journal_at = SystemClock.now_monotonic_ns().0;
                    Ok(())
                },
                Some(&mut trace),
            )
            .await;
        server.abort();
        assert_eq!(sends.load(Ordering::Acquire), 1);
        assert!(
            0 < trace.get(LatencyStage::Signed) && trace.get(LatencyStage::Signed) <= journal_at
        );
        assert_eq!(trace.get(LatencyStage::WireSent), 0);
        assert_eq!(result.is_ok(), status == 200);
        if status == 200 {
            assert!(trace.get(LatencyStage::VenueAck) >= journal_at);
        } else {
            assert_eq!(trace.get(LatencyStage::VenueAck), 0);
        }
    }
}

#[tokio::test]
async fn post_sign_send_failure_persists_coi_and_shutdown_settles_without_double_release() {
    let (url, _nonce_hits, send_hits, srv) =
        spawn_mock_send_server(500, r#"{"code":500,"message":"gateway timeout"}"#).await;
    let trading = LighterTrading::mock_multi_lane_test_client(&url, 0, 7, None, None);

    let sys_clock = SystemClock;
    let clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
    let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let jpath = std::env::temp_dir().join(format!("aleph-el-b3-{}.jsonl", uuid::Uuid::new_v4()));
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();

    let res = trading
        .place_order_with_pre_send_hook(sample_order(), |id| {
            journal.append(
                &crate::execution::journal::ExecutionJournalRecord::IntentAccepted202 {
                    client_id: "el-lt-postsign".to_owned(),
                    order_id: Some(id.tx_hash.clone()),
                    journal_ns: JournalNs(sys_clock.now_unix_ns()),
                    http_status: None,
                    status: Some(format!(
                        "signed_pre_send:coi={};qty={};price={}",
                        id.client_order_index, id.normalized_size, id.normalized_price
                    )),
                },
            )
        })
        .await
        .unwrap_err();
    srv.abort();
    let identity = match res {
        PlaceOrderPreSendError::PostSign { identity, .. } => identity,
        other => panic!("expected PostSign, got {other:?}"),
    };
    assert_eq!(send_hits.load(Ordering::Acquire), 1);
    let coi = identity.client_order_index;
    assert!(coi > 0);
    let jtext = std::fs::read_to_string(&jpath).unwrap();
    assert!(jtext.contains(&format!("signed_pre_send:coi={coi};")));

    let disp = mk_disp(
        "el-lt-postsign",
        SequentialLeg::Lighter,
        10,
        &mut risk,
        &mut journal,
        &ledger,
        &clock,
    );
    let mut active: HashMap<String, TrackedReservation> = HashMap::new();
    let _ = settle_dispatched_leg_outcome::<()>(
        disp,
        Err(LegDispatchError::Uncertain {
            err: anyhow::anyhow!("send failed after sign"),
            meta: Box::new(mk_meta(
                "el-lt-postsign",
                SequentialLeg::Lighter,
                "1.0",
                "0.0",
                None,
                Some(coi),
            )),
        }),
        &mut active,
    );
    assert_eq!(ledger.reserved_lots(), SizeLots::new(10));

    // An unchanged position and no open orders cannot resolve a conflicting
    // zero-fill terminal, even when the venue labels it canceled.
    let conflict = [lt_hist_q(coi, "canceled", "0", Some("9"), 25_000)];
    let unresolved = settle_shutdown_reservations_from_evidence_with_px(
        &mut active,
        "xyz:NVDA",
        Some(&[]),
        None,
        &HashMap::new(),
        Some(&[]),
        Some(&lt_pos("0", None)),
        Some(&conflict),
        |_, _, _, _| panic!("conflicting fills must not reach the terminal journal"),
    );
    assert!(unresolved.is_empty());
    assert!(active.contains_key("el-lt-postsign"));
    assert_eq!(ledger.reserved_lots(), SizeLots::new(10));

    let hist = [lt_hist_q(coi, "filled", "1.0", Some("99.75"), 25_000)];
    let ev = lt_pos("1.0", Some(25_000));
    let settled = settle_shutdown_reservations_from_evidence_with_px(
        &mut active,
        "xyz:NVDA",
        Some(&[]),
        None,
        &HashMap::new(),
        Some(&[]),
        Some(&ev),
        Some(&hist),
        |meta, filled, avg_px, status| {
            journal.append(
                &crate::execution::journal::ExecutionJournalRecord::IntentTerminal {
                    client_id: meta.client_id.clone(),
                    order_id: meta.lighter_coi.map(|id| id.to_string()),
                    status: format!("shutdown_reconciled:{status}"),
                    filled_qty: filled.to_string(),
                    avg_price: avg_px.map(|p| p.to_string()),
                    journal_ns: JournalNs(sys_clock.now_unix_ns()),
                    positions: None,
                },
            )
        },
    );
    assert_eq!(
        settled,
        vec![("el-lt-postsign".to_owned(), d("1.0"), "filled".to_owned())]
    );
    assert!(active.is_empty());
    assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

    // Re-running shutdown settlement is a strict no-op (no double release).
    let rerun = settle_shutdown_reservations_from_evidence_with_px(
        &mut active,
        "xyz:NVDA",
        Some(&[]),
        None,
        &HashMap::new(),
        Some(&[]),
        Some(&ev),
        Some(&hist),
        |_, _, _, _| anyhow::bail!("must not be called again"),
    );
    assert!(rerun.is_empty());

    let jtext = std::fs::read_to_string(&jpath).unwrap();
    assert!(jtext.contains("\"avg_price\":\"99.75\""));
    let _ = std::fs::remove_file(&jpath);
}

#[test]
fn lighter_terminal_vwap_distinguishes_same_limit_different_fills_and_preserves_unknown() {
    let mut act_other = lt_active(999);
    act_other.owner_account_index = 0;
    act_other.market_index = 0;

    // Order A: single fill 1.0 @ 99.80 (limit=100.00).
    let conf_a = verify_lighter_order_terminal_detail(
        201,
        true,
        d("0"),
        d("1.0"),
        std::slice::from_ref(&act_other),
        &[lt_hist_q(201, "filled", "1.0", Some("99.80"), 30_000)],
        &lt_pos("1.0", Some(30_000)),
    )
    .unwrap()
    .unwrap();
    assert_eq!(conf_a.avg_fill_px, Some(d("99.80")));

    // Order B: split fills 0.4 @ 99.50 + 0.6 @ 99.90 => quote 99.74 (same limit=100.00).
    let conf_b = verify_lighter_order_terminal_detail(
        202,
        true,
        d("1.0"),
        d("1.0"),
        std::slice::from_ref(&act_other),
        &[lt_hist_q(202, "filled", "1.0", Some("99.74"), 31_000)],
        &lt_pos("2.0", Some(31_000)),
    )
    .unwrap()
    .unwrap();
    assert_eq!(conf_b.avg_fill_px, Some(d("99.74")));
    assert_ne!(conf_a.avg_fill_px, conf_b.avg_fill_px);

    // Distinct VWAP prices yield distinct SequentialBasisEngine shortfall attribution.
    let run_engine_with_leg2_px = |leg2_px: Decimal| {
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
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1)
                .unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();
        let e_good =
            NormalizedLegBook::from_l1(1_010, 1_010, d("99.99"), d("5.0"), d("100.00"), d("5.0"))
                .unwrap();
        let l_good =
            NormalizedLegBook::from_l1(1_010, 1_010, d("100.15"), d("5.0"), d("100.16"), d("5.0"))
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
        let _ = engine
            .on_leg2_terminal(SequentialLegTerminalInput {
                now_ms: 1_025,
                mono_ns: 4_000_000,
                client_id: &cid2,
                venue_order_id: Some("lt-1"),
                filled_qty: qty1,
                avg_fill_px: leg2_px,
                fee_usd: 0.0,
                status_label: "filled",
                entropy_book: &e_good,
                lighter_book: &l_good,
                daily_loss: &guard,
            })
            .unwrap();
        engine.is_records().last().unwrap().clone()
    };

    let rec_a = run_engine_with_leg2_px(conf_a.avg_fill_px.unwrap());
    let rec_b = run_engine_with_leg2_px(conf_b.avg_fill_px.unwrap());
    assert_eq!(rec_a.fill_leg2_px, d("99.80"));
    assert_eq!(rec_b.fill_leg2_px, d("99.74"));
    assert!(
        (rec_a.total_shortfall_usd - rec_b.total_shortfall_usd).abs() > 1e-6,
        "distinct fill VWAPs must produce distinct cash/shortfall attribution"
    );

    // Unknown quote notional is preserved as None, never synthesized from limit_price.
    let conf_unknown = verify_lighter_order_terminal_detail(
        203,
        true,
        d("0"),
        d("1.0"),
        &[],
        &[lt_hist_q(203, "filled", "1.0", None, 32_000)],
        &lt_pos("1.0", Some(32_000)),
    )
    .unwrap()
    .unwrap();
    assert_eq!(conf_unknown.avg_fill_px, None);

    // Zero/negative quote notional on positive fill fails closed.
    assert!(
        lighter_order_avg_fill_price(&lt_hist_q(204, "filled", "1.0", Some("0"), 33_000)).is_err()
    );
}

#[test]
fn periodic_refresh_watermark_guard_rejects_stale_zero_snapshot_and_active_reservations() {
    let mut guard = VenuePositionWatermarkGuard::default();
    guard.advance_entropy(50_000);
    guard.advance_lighter(20_000);

    // Older Lighter tx_time (19_000 < 20_000) or missing tx_time must be rejected.
    assert_eq!(
        guard.accept_refresh_with_positions(50_100, None, Some(19_000), false),
        RefreshDecision::RejectStaleLighter {
            snapshot_tx_time: Some(19_000),
            watermark_tx_time: 20_000,
        }
    );
    assert_eq!(
        guard.accept_refresh_with_positions(50_100, None, None, false),
        RefreshDecision::RejectStaleLighter {
            snapshot_tx_time: None,
            watermark_tx_time: 20_000,
        }
    );

    // Older or zero HL state timestamp must be rejected.
    assert_eq!(
        guard.accept_refresh_with_positions(49_999, None, Some(20_500), false),
        RefreshDecision::RejectStaleEntropy {
            snapshot_ms: 49_999,
            watermark_ms: 50_000,
        }
    );
    assert_eq!(
        guard.accept_refresh_with_positions(0, None, Some(20_500), false),
        RefreshDecision::RejectStaleEntropy {
            snapshot_ms: 0,
            watermark_ms: 50_000,
        }
    );

    // Active uncertain reservations block periodic overwrite even with newer timestamps.
    assert_eq!(
        guard.accept_refresh_with_positions(51_000, None, Some(21_000), true),
        RefreshDecision::RejectActiveReservations
    );

    // Monotonically newer snapshots with no active reservations are accepted and advance watermarks.
    assert_eq!(
        guard.accept_refresh_with_positions(51_000, None, Some(20_500), false),
        RefreshDecision::Accept {
            entropy_ms: 51_000,
            lighter_tx_time: 20_500,
        }
    );
    assert_eq!(
        guard.accept_refresh_with_positions(50_999, None, Some(20_500), false),
        RefreshDecision::RejectStaleEntropy {
            snapshot_ms: 50_999,
            watermark_ms: 51_000,
        }
    );
}
