use aleph_domain::{
    Clock, JournalNs, LatencyTrace, RejectEffect, VenueId, VenueMarketId, VirtualClock,
};
use aleph_exec::{
    ExecutionJournal, ExecutionJournalRecord, GatewayError, OmsCreateRequest, OmsOrderIdRef,
    OmsRejectedRequest, OmsSide, OmsTimeInForce, OrderSubmitRequest, ReconciledRecovery,
    SimFaultHook, SimVenueGateway, UnifiedOms, VenueGateway, epoch_sidecar_path,
};
use rust_decimal::Decimal;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_journal(name: &str) -> (PathBuf, PathBuf) {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "aleph-dst-faults-{name}-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp journal dir");
    let jpath = dir.join("exec.journal.jsonl");
    (dir, jpath)
}

fn cleanup_dir(dir: PathBuf, jpath: &Path) {
    let _ = fs::remove_file(epoch_sidecar_path(jpath));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn recovery_blocks_when_order_remains_open_or_cancel_uncertain() {
    let (dir, jpath) = temp_journal("open_cancel_uncertain");
    let clk = VirtualClock::new(1_700_000_000_000);
    let mkt = VenueMarketId(1002);
    let mut gw = SimVenueGateway::new(VenueId::ARCUS, clk.clone());

    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    journal
        .write_session_start("arcus", "t3", "ETH", JournalNs(clk.now_unix_ns()))
        .unwrap();
    let cid = "e-0001-000000000001";
    let px = Decimal::new(200_000, 2);
    let qty = Decimal::new(10, 1); // 1.0
    journal
        .append(&ExecutionJournalRecord::IntentPendingCreate {
            client_id: cid.into(),
            venue: "arcus".into(),
            market_id: mkt.0,
            side: "buy".into(),
            qty: qty.to_string(),
            price: px.to_string(),
            journal_ns: JournalNs(clk.now_unix_ns()),
            kind: None,
        })
        .unwrap();
    let ack = gw
        .submit_quote(&OrderSubmitRequest {
            client_id: cid.into(),
            market_id: mkt,
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price: px,
            qty,
        })
        .unwrap();
    journal
        .append(&ExecutionJournalRecord::IntentAccepted202 {
            client_id: cid.into(),
            order_id: Some(ack.order_id.clone()),
            journal_ns: JournalNs(clk.now_unix_ns()),
            http_status: Some(200),
            status: Some("open".into()),
        })
        .unwrap();
    drop(journal);

    // Crash occurred before IntentTerminal / CleanShutdown -> restart MUST fail.
    assert!(ExecutionJournal::open_and_check_restart(&jpath).is_err());

    // Recover fresh OMS and inject CancelReject(Unknown) on cancel during reconciliation.
    let mut oms = UnifiedOms::new();
    oms.submit_create(OmsCreateRequest {
        client_id: cid.into(),
        venue_id: VenueId::ARCUS,
        market_id: mkt,
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: px,
        qty,
        trace: LatencyTrace::default(),
    })
    .unwrap();
    let snap = gw.reconcile_open_orders(mkt).unwrap();
    assert_eq!(snap.open_orders.len(), 1);
    oms.on_exchange_open(OmsOrderIdRef::ClientId(cid), Some(&ack.order_id), px, qty)
        .unwrap();

    // Inject ambiguous cancel error -> gateway still has open order, OMS keeps full reserve.
    gw.set_fault_hook(SimFaultHook::CancelReject {
        effect: RejectEffect::Unknown,
        reason: "502_cancel_ambiguous".into(),
    });
    let cancel_err = gw.cancel_order(mkt, cid, Some(&ack.order_id)).unwrap_err();
    assert!(matches!(
        cancel_err,
        GatewayError::Rejected {
            effect: RejectEffect::Unknown,
            ..
        }
    ));
    let rej_out = oms
        .on_exchange_rejected(
            OmsOrderIdRef::ClientId(cid),
            OmsRejectedRequest::Cancel,
            RejectEffect::Unknown,
            "502_cancel_ambiguous",
            None,
        )
        .unwrap();
    assert!(rej_out.reconcile_required);
    assert_eq!(oms.total_reserved_qty(Some(mkt), Some(OmsSide::Buy)), qty);
    assert_eq!(gw.open_order_count(), 1);

    // Clear fault hook, retry cancel, and reconcile absence at watermark -> reservation releases.
    gw.set_fault_hook(SimFaultHook::None);
    let cack = gw.cancel_order(mkt, cid, Some(&ack.order_id)).unwrap();
    let abs_out = oms
        .on_reconciled_absent(OmsOrderIdRef::ClientId(cid), cack.venue_filled_qty)
        .unwrap();
    assert!(!abs_out.fill_coverage_pending);
    assert_eq!(
        oms.total_reserved_qty(Some(mkt), Some(OmsSide::Buy)),
        Decimal::ZERO
    );

    let summary = ExecutionJournal::record_reconciled_recovery(
        &jpath,
        &ReconciledRecovery {
            recovered_epoch: 1,
            resolved_client_ids: vec![cid.into()],
            venues: vec!["arcus".into()],
            evidence: "reconciled_after_cancel_retry".into(),
        },
        JournalNs(clk.now_unix_ns()),
    )
    .unwrap();
    assert_eq!(summary.next_session_epoch, 2);
    cleanup_dir(dir, &jpath);
}

#[test]
fn recovery_retains_reservation_when_fill_watermark_is_stale() {
    let (dir, jpath) = temp_journal("stale_watermark");
    let clk = VirtualClock::new(1_700_000_000_000);
    let mkt = VenueMarketId(1002);
    let mut gw = SimVenueGateway::new(VenueId::ARCUS, clk.clone());

    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    journal
        .write_session_start("arcus", "t3", "ETH", JournalNs(clk.now_unix_ns()))
        .unwrap();
    let cid = "e-0001-000000000002";
    let px = Decimal::new(200_000, 2);
    let qty = Decimal::new(10, 1); // 1.0
    journal
        .append(&ExecutionJournalRecord::IntentPendingCreate {
            client_id: cid.into(),
            venue: "arcus".into(),
            market_id: mkt.0,
            side: "buy".into(),
            qty: qty.to_string(),
            price: px.to_string(),
            journal_ns: JournalNs(clk.now_unix_ns()),
            kind: None,
        })
        .unwrap();
    let ack = gw
        .submit_quote(&OrderSubmitRequest {
            client_id: cid.into(),
            market_id: mkt,
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price: px,
            qty,
        })
        .unwrap();
    journal
        .append(&ExecutionJournalRecord::IntentAccepted202 {
            client_id: cid.into(),
            order_id: Some(ack.order_id.clone()),
            journal_ns: JournalNs(clk.now_unix_ns()),
            http_status: Some(200),
            status: Some("open".into()),
        })
        .unwrap();
    drop(journal);

    // Order fills at t+10ms, disappearing from open_orders on the venue.
    clk.advance_ms(10);
    let stale_watermark_ns = clk.now_unix_ns() - 5_000_000;
    let fill = gw.simulate_fill(cid, qty, px).unwrap();
    assert_eq!(gw.open_order_count(), 0);
    assert!(fill.timestamp_ns > stale_watermark_ns);

    let mut oms = UnifiedOms::new();
    oms.submit_create(OmsCreateRequest {
        client_id: cid.into(),
        venue_id: VenueId::ARCUS,
        market_id: mkt,
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: px,
        qty,
        trace: LatencyTrace::default(),
    })
    .unwrap();
    oms.on_exchange_open(OmsOrderIdRef::ClientId(cid), Some(&ack.order_id), px, qty)
        .unwrap();

    // With stale watermark (< fill.timestamp_ns), fill is NOT covered yet; venue absent with known filled qty
    // or unknown fill leaves `fill_coverage_pending = true` and retains worst-case reservation!
    let stale_out = oms
        .on_reconciled_absent(OmsOrderIdRef::ClientId(cid), fill.fill_qty)
        .unwrap();
    assert!(stale_out.fill_coverage_pending);
    assert_eq!(oms.fill_coverage_pending_count(), 1);
    assert_eq!(oms.total_reserved_qty(Some(mkt), Some(OmsSide::Buy)), qty);
    // Restart barrier remains blocked until recovery proof is appended.
    assert!(ExecutionJournal::open_and_check_restart(&jpath).is_err());

    // Once fill watermark advances and fill history is applied to OMS, coverage clears & releases reserve.
    let fresh_snap = gw.reconcile_open_orders(mkt).unwrap();
    assert!(fresh_snap.fill_watermark_unix_ns >= fill.timestamp_ns);
    let fill_out = oms.on_fill(fill.clone()).unwrap();
    assert!(!fill_out.fill_coverage_pending);
    assert_eq!(oms.fill_coverage_pending_count(), 0);
    assert_eq!(
        oms.total_reserved_qty(Some(mkt), Some(OmsSide::Buy)),
        Decimal::ZERO
    );

    let summary = ExecutionJournal::record_reconciled_recovery(
        &jpath,
        &ReconciledRecovery {
            recovered_epoch: 1,
            resolved_client_ids: vec![cid.into()],
            venues: vec!["arcus".into()],
            evidence: "fill_watermark_caught_up".into(),
        },
        JournalNs(clk.now_unix_ns()),
    )
    .unwrap();
    assert_eq!(summary.next_session_epoch, 2);
    cleanup_dir(dir, &jpath);
}

#[test]
fn recovery_cancel_partial_fill_race_conserves_exposure_and_cash() {
    let (dir, jpath) = temp_journal("partial_fill_cancel_race");
    let clk = VirtualClock::new(1_700_000_000_000);
    let mkt = VenueMarketId(1002);
    let mut primary_gw = SimVenueGateway::new(VenueId::ARCUS, clk.clone());
    let mut hedge_gw = SimVenueGateway::new(VenueId::LIGHTER_CORE, clk.clone());

    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    journal
        .write_session_start("arcus", "t3", "ETH", JournalNs(clk.now_unix_ns()))
        .unwrap();
    let cid = "e-0001-000000000003";
    let px = Decimal::new(200_000, 2);
    let orig_qty = Decimal::new(10, 1); // 1.0
    let partial_qty = Decimal::new(4, 1); // 0.4
    journal
        .append(&ExecutionJournalRecord::IntentPendingCreate {
            client_id: cid.into(),
            venue: "arcus".into(),
            market_id: mkt.0,
            side: "buy".into(),
            qty: orig_qty.to_string(),
            price: px.to_string(),
            journal_ns: JournalNs(clk.now_unix_ns()),
            kind: None,
        })
        .unwrap();
    let ack = primary_gw
        .submit_quote(&OrderSubmitRequest {
            client_id: cid.into(),
            market_id: mkt,
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price: px,
            qty: orig_qty,
        })
        .unwrap();
    journal
        .append(&ExecutionJournalRecord::IntentAccepted202 {
            client_id: cid.into(),
            order_id: Some(ack.order_id.clone()),
            journal_ns: JournalNs(clk.now_unix_ns()),
            http_status: Some(200),
            status: Some("open".into()),
        })
        .unwrap();
    drop(journal);

    // Partial fill of 0.4 occurs right before cancel removes remaining 0.6.
    let fill = primary_gw.simulate_fill(cid, partial_qty, px).unwrap();
    let cack = primary_gw
        .cancel_order(mkt, cid, Some(&ack.order_id))
        .unwrap();
    assert_eq!(cack.venue_filled_qty, partial_qty);

    let mut oms = UnifiedOms::new();
    oms.submit_create(OmsCreateRequest {
        client_id: cid.into(),
        venue_id: VenueId::ARCUS,
        market_id: mkt,
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: px,
        qty: orig_qty,
        trace: LatencyTrace::default(),
    })
    .unwrap();
    oms.on_exchange_open(
        OmsOrderIdRef::ClientId(cid),
        Some(&ack.order_id),
        px,
        orig_qty,
    )
    .unwrap();

    // Apply cancel ack first (simulating late fill race): OMS retains pending_fill_coverage for 0.4!
    let race_out = oms
        .on_reconciled_absent(OmsOrderIdRef::ClientId(cid), cack.venue_filled_qty)
        .unwrap();
    assert!(race_out.fill_coverage_pending);
    assert_eq!(
        oms.total_reserved_qty(Some(mkt), Some(OmsSide::Buy)),
        partial_qty
    );

    // Apply delayed fill of 0.4 -> hedge demand equals exact 0.4 sell, reservation clears cleanly.
    let fill_out = oms.on_fill(fill.clone()).unwrap();
    assert!(!fill_out.fill_coverage_pending);
    let hd = fill_out.hedge_demand.expect("partial fill requires hedge");
    assert_eq!(hd.qty, partial_qty);
    assert_eq!(hd.hedge_side, OmsSide::Sell);
    assert_eq!(
        oms.total_reserved_qty(Some(mkt), Some(OmsSide::Buy)),
        Decimal::ZERO
    );

    let hedge_ack = hedge_gw
        .submit_quote(&OrderSubmitRequest {
            client_id: "h-0001-000000000001".into(),
            market_id: VenueMarketId(1),
            side: hd.hedge_side,
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: false,
            price: px,
            qty: hd.qty,
        })
        .unwrap();
    let hedged_qty: Decimal = hedge_ack.fills.iter().map(|f| f.fill_qty).sum();
    assert_eq!(hedged_qty, partial_qty);

    let summary = ExecutionJournal::record_reconciled_recovery(
        &jpath,
        &ReconciledRecovery {
            recovered_epoch: 1,
            resolved_client_ids: vec![cid.into()],
            venues: vec!["arcus".into(), "lighter_core".into()],
            evidence: "partial_fill_hedged_and_residual_canceled".into(),
        },
        JournalNs(clk.now_unix_ns()),
    )
    .unwrap();
    assert_eq!(summary.next_session_epoch, 2);
    let reopened = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    assert_eq!(reopened.session_epoch(), 2);
    cleanup_dir(dir, &jpath);
}
