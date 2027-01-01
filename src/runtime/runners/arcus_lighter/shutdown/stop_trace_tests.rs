use super::{LegDispatchError, LighterStopTrace};
use crate::exchange::{OrderParams, OrderType, Side};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::exchanges::lighter::trading::pre_send::{PlaceOrderPreSendError, SignedOrderIdentity};
use crate::order_tracker::{OrderSide, OrderTracker};
use aleph_domain::{LatencyStage, LatencyTrace};
use rust_decimal::Decimal;
use std::sync::Arc;

/// Start at the tracker state left by an ambiguous send. No WS session or
/// usable HTTP endpoint is needed to reach either pre-sign admission check.
async fn tracker_guard(ws_preferred: bool, prior_terminal: bool) -> anyhow::Error {
    let tracker = Arc::new(OrderTracker::new());
    let mut client =
        LighterTrading::mock_multi_lane_test_client("offline:synthetic", 1, 7, None, None);
    client.set_order_tracker(Arc::clone(&tracker));
    tracker.force_sync_position(1.0);
    assert!(tracker.start_tracking_order(42, OrderSide::Buy, 100.0, 0.25, false));
    tracker.mark_submission_uncertain(42);
    tracker.require_reconciliation();
    let epoch = tracker.reconciliation_epoch();

    // Shutdown can verify a single order and refresh position without a
    // full cleanup. Neither operation may clear the reconciliation gate.
    if prior_terminal {
        client
            .confirm_tracker_order_terminal(42, Decimal::ZERO, Decimal::ONE)
            .unwrap();
    }
    tracker.force_sync_position(1.0);
    let pending = tracker.locally_tracked_recovery_cois();
    assert_eq!(pending.contains(&42), !prior_terminal);
    assert!(tracker.needs_reconciliation());

    let close = OrderParams {
        side: Side::Sell,
        size: 0.5,
        price: 100.0,
        order_type: OrderType::Ioc,
        reduce_only: true,
    };
    let mut trace = LatencyTrace::new();
    let on_signed = |_: &SignedOrderIdentity| -> anyhow::Result<()> {
        panic!("unverified reduce-only must stop before signing")
    };
    let outcome = if ws_preferred {
        client
            .place_order_ws_preferred_traced(close, None, 1_000, on_signed, Some(&mut trace))
            .await
    } else {
        client
            .place_order_with_trace(close, on_signed, Some(&mut trace))
            .await
    };
    let Err(PlaceOrderPreSendError::PreSubmit(err)) = outcome else {
        panic!("expected a local pre-submit failure");
    };
    for stage in [
        LatencyStage::Signed,
        LatencyStage::WireSent,
        LatencyStage::VenueAck,
    ] {
        assert_eq!(trace.get(stage), 0);
    }
    assert_eq!(tracker.reconciliation_epoch(), epoch);
    assert!(tracker.needs_reconciliation());
    assert_eq!(tracker.locally_tracked_recovery_cois(), pending);
    err
}

#[tokio::test]
async fn lighter_stop_stage_separates_position_read_and_local_guard() {
    let mut stop = LighterStopTrace::default();
    let failure = stop.position_read(tracker_guard(true, false).await);
    assert!(matches!(failure, LegDispatchError::PreSubmit(_)));
    assert_eq!(
        stop.annotate("loop".into()),
        "loop [lighter_stop_stage=position_read]"
    );
    for ws_preferred in [false, true] {
        for prior_terminal in [false, true] {
            let mut stop = LighterStopTrace::default();
            let failure = stop.pre_submit(
                tracker_guard(ws_preferred, prior_terminal).await,
                &LatencyTrace::new(),
            );
            assert!(matches!(failure, LegDispatchError::PreSubmit(_)));
            assert_eq!(
                stop.annotate("loop".into()),
                "loop [lighter_stop_stage=tracker_reconciliation] [lighter_stop_signing=not_observed]",
                "ws_preferred={ws_preferred}, prior_terminal={prior_terminal}"
            );
        }
    }
}

#[tokio::test]
async fn lighter_stop_stage_rejects_dynamic_guard_text_and_omits_payloads() {
    for raw in [
        tracker_guard(false, false).await.to_string(),
        "synthetic payload".into(),
    ] {
        let mut stop = LighterStopTrace::default();
        let LegDispatchError::PreSubmit(err) =
            stop.pre_submit(anyhow::Error::msg(raw.clone()), &LatencyTrace::new())
        else {
            panic!("pre-submit must stay pre-submit");
        };
        assert_eq!(err.to_string(), raw);
        assert_eq!(
            stop.annotate("loop".into()),
            "loop [lighter_stop_stage=order_pre_submit] [lighter_stop_signing=not_observed]"
        );
    }
    let mut stop = LighterStopTrace::default();
    assert_eq!(stop.annotate("loop".into()), "loop");
    stop.post_sign();
    assert_eq!(
        stop.annotate("loop".into()),
        "loop [lighter_stop_stage=post_sign_error]"
    );
}

#[tokio::test]
async fn lighter_stop_signing_separates_guard_before_callback_from_failed_or_completed_append() {
    let mut trace = LatencyTrace::new();
    trace.set_signed(aleph_domain::MonotonicNs(17));
    let mut guarded = LighterStopTrace::default();
    let failure = guarded.pre_submit(tracker_guard(true, false).await, &trace);
    assert!(matches!(failure, LegDispatchError::PreSubmit(_)));
    assert_eq!(
        guarded.annotate("loop".into()),
        "loop [lighter_stop_stage=tracker_reconciliation] [lighter_stop_signing=signed_before_callback]"
    );

    // The callback is stronger evidence than a missing clock sample.
    let mut failed = LighterStopTrace::default();
    let error = failed
        .signed_append(Err(anyhow::anyhow!("synthetic journal payload")))
        .unwrap_err();
    let LegDispatchError::PreSubmit(err) = failed.pre_submit(error, &LatencyTrace::new()) else {
        panic!("an append failure must stay pre-submit");
    };
    assert_eq!(err.to_string(), "synthetic journal payload");
    assert_eq!(
        failed.annotate("loop".into()),
        "loop [lighter_stop_stage=signed_journal] [lighter_stop_signing=append_failed]"
    );

    let mut appended = LighterStopTrace::default();
    appended.signed_append(Ok(())).unwrap();
    assert_eq!(appended.annotate("loop".into()), "loop");
    let failure = appended.pre_submit(anyhow::anyhow!("synthetic refusal"), &trace);
    assert!(matches!(failure, LegDispatchError::PreSubmit(_)));
    assert_eq!(
        appended.annotate("loop".into()),
        "loop [lighter_stop_stage=order_pre_submit] [lighter_stop_signing=appended]"
    );
}

#[test]
fn lighter_stop_stage_retains_ordered_history_gaps_across_both_passes() {
    let mut stop = LighterStopTrace::default();
    assert_eq!(stop.annotate("loop".into()), "loop");
    stop.history_before
        .extend(["ws_gap", "rest_error", "rest_blocked"]);
    let _ = stop.position_read(anyhow::anyhow!("synthetic private message"));
    stop.history_after.extend(["rest_gap", "rest_complete"]);
    assert_eq!(
        stop.annotate("loop".into()),
        "loop [lighter_stop_stage=position_read] [lighter_history_before=ws_gap,rest_error,rest_blocked] [lighter_history_after=rest_gap,rest_complete]"
    );
}

#[tokio::test]
async fn lighter_pre_submit_persists_exact_stage_before_shutdown_summary() {
    use super::{ExecutionJournalRecord as Record, SequentialLeg};
    use crate::execution::journal::{ExecutionJournal, epoch_sidecar_path};
    use aleph_domain::JournalNs;
    for (shutdown, position, expected) in [
        (true, true, Some("position_read")),
        (true, false, Some("tracker_reconciliation")),
        (false, true, None),
    ] {
        let path = std::env::temp_dir().join(format!("lt-stage-{}", uuid::Uuid::new_v4()));
        let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
        journal
            .write_session_start("synthetic", "sequential_basis", "TEST", JournalNs(1))
            .unwrap();
        journal
            .append(&Record::IntentPendingCreate {
                client_id: "stop".into(),
                venue: "lighter".into(),
                market_id: 1,
                side: "SELL".into(),
                qty: "1".into(),
                price: "1".into(),
                journal_ns: JournalNs(2),
                kind: Some("reduce_only_ioc".into()),
            })
            .unwrap();
        let terminal = Record::IntentTerminal {
            client_id: "stop".into(),
            order_id: None,
            status: "pre_submit_failed".into(),
            filled_qty: "0".into(),
            avg_price: None,
            journal_ns: JournalNs(3),
            positions: None,
        };
        let mut stop = LighterStopTrace {
            during_shutdown: shutdown,
            ..Default::default()
        };
        let err = tracker_guard(true, false).await;
        let _ = if position {
            stop.position_read(err)
        } else {
            stop.pre_submit(err, &LatencyTrace::new())
        };
        stop.record_pre_submit(&mut journal, SequentialLeg::Lighter, &terminal)
            .unwrap();
        assert!(!journal.is_unresolved("stop"));
        drop(journal);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.lines().count(), 3);
        let tail = raw.lines().last().unwrap();
        let projected = serde_json::from_str::<serde_json::Value>(tail).unwrap();
        assert_eq!(
            projected
                .get("lighter_pre_submit_stage")
                .and_then(|v| v.as_str()),
            expected
        );
        assert!(!tail.contains("reconciliation before unverified"));
        assert_eq!(serde_json::from_str::<Record>(tail).unwrap(), terminal);
        // A local unsent terminal never substitutes for clean shutdown.
        assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
        std::fs::remove_file(epoch_sidecar_path(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
    }
}
