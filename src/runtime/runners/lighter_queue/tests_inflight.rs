//! An empty order/history lookup is never evidence that a signed order was not sent.
use super::super::{
    tests::{sample_config, scripted_lookups, temp_dir},
    venue::QueueFillEvent,
};
use super::*;

const START: u64 = 1_800_000_000_000;
const COI: i64 = 41;

fn pending(wal: &mut ExecutionJournal, ioc: bool) -> SessionJournal<'_> {
    let ns = journal_ns_from_ms(START).unwrap();
    wal.write_session_start("robinhood", "track03_lighter_queue_mm", "META", ns)
        .unwrap();
    wal.append(&ExecutionJournalRecord::IntentPendingCreate {
        client_id: COI.to_string(),
        venue: "robinhood".to_owned(),
        market_id: 13,
        side: "buy".to_owned(),
        qty: "0.0400".to_owned(),
        price: "690.0".to_owned(),
        journal_ns: ns,
        kind: Some(
            if ioc {
                "reduce_only_ioc:test"
            } else {
                "post_only_open"
            }
            .to_owned(),
        ),
    })
    .unwrap();
    let mut journal = SessionJournal {
        wal,
        write_failed: false,
        tracked: HashMap::new(),
        history_limited: false,
    };
    journal.track(COI, START);
    journal
}

fn snapshot() -> PrivateDrainSnapshot {
    PrivateDrainSnapshot {
        ws_ready: true,
        ..Default::default()
    }
}

#[test]
fn terminal_receipt_must_fit_the_signed_size_and_observed_fills() {
    for ioc in [false, true] {
        let dir = temp_dir("terminal_bounds");
        let cfg = sample_config(&dir);
        let mut wal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
        let mut journal = pending(&mut wal, ioc);
        let mut oms = LighterQueueOms::new(cfg.arm.clone(), 100.0, 1_500, None).unwrap();
        if ioc {
            oms.on_fill(3, None, QuoteSide::Ask, 690., 0.04, 0., START);
            oms.record_inflight_ioc(COI, QuoteSide::Bid, 0.04, true, START);
        } else {
            oms.record_place_pending(QuoteSide::Bid, COI, 690., 0.04, false, true, START)
                .unwrap();
            oms.on_order_resting(COI, Some(411));
            oms.record_cancel_pending(COI, START + 10);
        }
        let resolve = |oms: &mut LighterQueueOms, journal: &mut SessionJournal<'_>, receipt| {
            reconcile::resolve_terminal(
                oms,
                journal,
                COI,
                None,
                START + 100,
                "canceled".into(),
                receipt,
            )
        };
        assert!(
            oms.on_fill(4, Some(COI), QuoteSide::Bid, 690., 0.02, 0., START + 20)
                .applied
        );
        for receipt in [
            (None, None),
            (Some(f64::NAN), None),
            (Some(-0.01), None),
            (Some(0.01), None),
            (Some(0.05), None),
            (Some(0.02), Some(f64::INFINITY)),
            (Some(0.02), Some(0.0)),
        ] {
            assert!(resolve(&mut oms, &mut journal, receipt).is_err());
            assert!(oms.has_any_order());
            assert!(journal.tracked.contains_key(&COI));
            assert_eq!(journal.wal.unresolved_count(), 1);
        }
        if !ioc {
            // Unlike a reduce-only IOC, a maker has no guarded residual path.
            assert!(resolve(&mut oms, &mut journal, (Some(0.03), None)).is_err());
            assert!(oms.has_any_order());
            assert_eq!(journal.wal.unresolved_count(), 1);
            assert!(
                oms.on_fill(5, Some(COI), QuoteSide::Bid, 690., 0.01, 0., START + 50)
                    .applied
            );
        }
        resolve(&mut oms, &mut journal, (Some(0.03), None)).unwrap();
        assert!(!oms.has_any_order());
        assert_eq!(journal.wal.unresolved_count(), 0);
        let log = std::fs::read_to_string(&cfg.journal_path).unwrap();
        assert_eq!(log.matches("intent_terminal").count(), 1);
        assert_eq!(log.contains("690.00000000"), !ioc);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn missing_after_deadline_preserves_oms_and_wal_until_late_fill() {
    for (ioc, uncertain, resting, cancel) in [
        (true, true, false, false),
        (true, false, false, false),
        (false, true, false, false),
        (false, false, true, false),
        (false, true, false, true),
    ] {
        let dir = temp_dir("delayed_history");
        let cfg = sample_config(&dir);
        let mut wal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
        let mut journal = pending(&mut wal, ioc);
        let mut oms = LighterQueueOms::new(cfg.arm.clone(), 100.0, 1_500, None).unwrap();
        if ioc {
            oms.on_fill(3, None, QuoteSide::Ask, 690., 0.04, 0., START);
            oms.record_inflight_ioc(COI, QuoteSide::Bid, 0.04, uncertain, START);
        } else {
            oms.record_place_pending(QuoteSide::Bid, COI, 690., 0.04, false, uncertain, START)
                .unwrap();
            if resting {
                oms.on_order_resting(COI, Some(411));
            }
            if cancel {
                oms.record_cancel_pending(COI, START + 50);
            }
        }
        let now = START + INFLIGHT_STALE_RECONCILE_MS;
        let api = scripted_lookups(vec![Ok(OrderLookupStatus::NotFoundOnVenue)]);
        let trade = |id| PrivateDrainSnapshot {
            new_fills: vec![QueueFillEvent {
                trade_id: id,
                coi: Some(COI),
                side: QuoteSide::Bid,
                price: 690.,
                size: 0.02,
                fee_usd: 0.,
                timestamp_ms: now,
            }],
            ..snapshot()
        };
        apply_drained_fills(&trade(7), &cfg, &mut oms, &mut journal, now + 7).unwrap();
        let outcome =
            reconcile_inflight_orders(&cfg, &api, &mut oms, &mut journal, &snapshot(), now + 8)
                .await;
        assert!(outcome.is_err());
        assert!(oms.has_any_order());
        assert!(journal.tracked.contains_key(&COI));
        assert_eq!(journal.wal.unresolved_count(), 1);
        apply_drained_fills(&trade(8), &cfg, &mut oms, &mut journal, now + 9).unwrap();
        assert!(!oms.has_any_order());
        assert_eq!(journal.wal.unresolved_count(), 0);
        let log = std::fs::read_to_string(&cfg.journal_path).unwrap();
        assert_eq!(log.matches("intent_terminal").count(), 1);
        assert!(!log.contains("intent_cancelled_locally"));
        assert!(!log.contains("not_found_after_partial"));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn a_late_exact_terminal_releases_once_without_polling_on_every_tick() {
    let dir = temp_dir("history_probe");
    let cfg = sample_config(&dir);
    let mut wal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let mut journal = pending(&mut wal, true);
    let mut oms = LighterQueueOms::new(cfg.arm.clone(), 100.0, 1_500, None).unwrap();
    oms.record_inflight_ioc(COI, QuoteSide::Bid, 0.04, true, START);
    let api = scripted_lookups(vec![
        Ok(OrderLookupStatus::NotFoundOnVenue),
        Ok(OrderLookupStatus::Terminal {
            status: "canceled-ioc".to_owned(),
            filled_qty: Some(0.),
            avg_price: None,
        }),
    ]);
    for elapsed in [500, 501, 600, 1499, 1500] {
        let res = reconcile_inflight_orders(
            &cfg,
            &api,
            &mut oms,
            &mut journal,
            &snapshot(),
            START + elapsed,
        )
        .await
        .unwrap();
        assert!(res.is_none());
        assert_eq!(oms.has_any_order(), elapsed < 1500);
        assert_eq!(journal.wal.unresolved_count(), usize::from(elapsed < 1500));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn throttled_history_stops_further_lookups_and_never_resolves_the_intent() {
    let dir = temp_dir("limited_history");
    let cfg = sample_config(&dir);
    let mut wal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let mut journal = pending(&mut wal, true);
    let mut oms = LighterQueueOms::new(cfg.arm.clone(), 100.0, 1_500, None).unwrap();
    oms.record_inflight_ioc(COI, QuoteSide::Bid, 0.04, true, START);
    let api = scripted_lookups(vec![
        Err(anyhow::anyhow!("429 Too Many Requests").context("order history")),
        Ok(OrderLookupStatus::Live),
    ]);
    for elapsed in [500, 1500] {
        assert!(
            reconcile_inflight_orders(
                &cfg,
                &api,
                &mut oms,
                &mut journal,
                &snapshot(),
                START + elapsed
            )
            .await
            .is_err()
        );
    }
    assert_eq!(
        api.lookup_order_status(COI, START + 1501).await.unwrap(),
        OrderLookupStatus::Live
    );
    assert!(oms.has_any_order());
    assert_eq!(journal.wal.unresolved_count(), 1);
    let _ = std::fs::remove_dir_all(dir);
}
