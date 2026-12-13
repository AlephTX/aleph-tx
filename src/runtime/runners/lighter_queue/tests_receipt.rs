use super::super::super::live::flatten_once_with_api;
use super::*;

// No position feed. Position cache can still contain an apparently fresh pre-IOC
// value when a terminal response is visible before the corresponding WS trade.
#[tokio::test(start_paused = true)]
async fn session_ioc_receipt_is_not_new_reduction_capacity() {
    for (qty, observed, late, stale, expected_iocs) in [
        (0.0122, 0.0122, 0.0, None, 1),
        (0.0122, 0.0, 0.0, None, 1),
        (0.0122, 0.0, 0.0, Some(0.0122), 1),
        (0.0061, 0.0, 0.0, None, 2),
        (0.0061, 0.0030, 0.0, None, 2),
        (0.0061, 0.0030, 0.0, Some(0.0092), 1),
        (0.0061, 0.0, 0.0, Some(0.0122), 1),
        (0.0061, 0.0, 0.0, Some(0.0), 1),
        // A matching late trade permits only the proven remainder. A larger
        // trade conflicts with the receipt even when REST echoes that remainder.
        (0.0061, 0.0, 0.0061, None, 2),
        (0.0061, 0.0, 0.0122, Some(0.0061), 1),
    ] {
        let dir = temp_dir("session_ioc_receipt");
        let mut cfg = sample_config(&dir);
        cfg.arm.strategy.max_inventory_hold_ms = 100;
        let api = std::sync::Arc::new(MockVenueApi::new(50.0, (690.0, 690.2)));
        {
            let mut st = api.state.lock();
            st.entry_blocked = true;
            st.first_ioc_receipt = Some(qty);
            if late > 0.0 {
                // Loop drains at 200 and 800 ms, then the post-lookup drain.
                for _ in 0..3 {
                    st.ioc_drains.push_back(PrivateDrainSnapshot {
                        ws_ready: true,
                        entry_blocked: true,
                        ..Default::default()
                    });
                }
            }
            if observed + late > 0.0 {
                let mut partial = late_fill();
                partial.entry_blocked = true;
                partial.new_fills[0].side = QuoteSide::Ask;
                partial.new_fills[0].size = observed + late;
                partial.new_fills[0].timestamp_ms = START + 200;
                st.ioc_drains.push_back(partial);
            }
            st.positions.push_back(Ok(0.0));
            if let Some(pos) = stale {
                st.positions.extend((0..20).map(|_| Ok(pos)));
            }
        }
        let venue = api.clone();
        let mut steps: VecDeque<ScriptedStep> = VecDeque::new();
        steps.push_back((
            50,
            690.,
            690.2,
            Some(Box::new(move || {
                let mut st = venue.state.lock();
                st.position = 0.0122;
                st.pending_fills.push(QueueFillEvent {
                    trade_id: 99,
                    coi: None,
                    side: QuoteSide::Bid,
                    price: 690.,
                    size: 0.0122,
                    fee_usd: 0.,
                    timestamp_ms: START + 50,
                });
            })),
        ));
        for dt in [150, 600, 10, 210] {
            steps.push_back((dt, 690., 690.2, None));
        }
        let result = run_session(&cfg, &api, START, steps, 1).await;
        let st = api.state.lock();
        assert_eq!(
            st.iocs, expected_iocs,
            "qty={qty} observed={observed} late={late} stale={stale:?}"
        );
        assert_eq!(st.cancel_all_calls, 1);
        assert_eq!(result.is_ok(), stale.is_none());
        assert_eq!(
            ExecutionJournal::check_clean_restart(&cfg.journal_path).is_ok(),
            stale.is_none()
        );
        if let Ok(summary) = result {
            assert_eq!(summary["final_pos_qty"], 0.0);
            assert_eq!(summary["realized_pnl_usd"].is_null(), observed < qty);
            assert_eq!(
                summary["exit_reason"],
                if observed == qty {
                    "duration_elapsed"
                } else {
                    "ioc_receipt_pending_fill"
                }
            );
            assert_eq!(
                summary["counters"]["fills"],
                1 + usize::from(observed + late > 0.0)
            );
            let filled: f64 = st.terminals.values().filter_map(|(_, q, _)| *q).sum();
            assert!((filled - 0.0122).abs() < 1e-10);
        }
        let log = std::fs::read_to_string(&cfg.journal_path).unwrap();
        assert_eq!(log.matches("intent_pending_create").count(), expected_iocs);
        assert_eq!(log.matches("intent_terminal").count(), expected_iocs);
        assert!(!log.contains("intent_cancelled_locally"));
        let first = log.lines().find(|s| s.contains("intent_terminal")).unwrap();
        assert!(first.contains(&format!(r#""filled_qty":"{qty:.8}""#)));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test(start_paused = true)]
async fn flatten_once_waits_for_signed_remainder_of_partial_receipt() {
    let dir = temp_dir("partial_flatten");
    let cfg = sample_config(&dir);
    for cold in [false, true] {
        for sign in [-1.0, 1.0] {
            for (stale, repeats) in [
                (0.04, 0),
                (0.04, 1),
                (0.03, 1),
                (0.01, 1),
                (0.0, 1),
                (-0.02, 1),
                (0.04, 12),
                (0.0, 12),
                (-0.02, 12),
            ] {
                let api = MockVenueApi::new(50.0, (690.0, 690.2));
                {
                    let mut st = api.state.lock();
                    st.ws_cold = cold;
                    st.position = sign * 0.04;
                    st.first_ioc_receipt = Some(0.02);
                    st.positions = VecDeque::from([Ok(st.position), Ok(st.position)]);
                    st.positions.extend((0..repeats).map(|_| Ok(sign * stale)));
                }
                let start = tokio::time::Instant::now();
                let clock = ManualClock::new(START);
                let result = flatten_once_with_api(&cfg, &api, &clock, true).await;
                let st = api.state.lock();
                let converged = repeats < 8;
                assert_eq!(st.iocs, if converged { 2 } else { 1 });
                // Only the first fill is scripted. Later receipts record the requested size.
                for (_, qty, _) in st.terminals.values() {
                    assert_eq!(*qty, Some(0.02));
                }
                if converged {
                    let report = result.unwrap();
                    assert_eq!(report["after_pos"], 0.0);
                    assert_eq!(
                        report["verification"],
                        if cold { "rest" } else { "rest_and_ws" }
                    );
                    assert_eq!(start.elapsed(), Duration::from_millis(1200 + 250 * repeats));
                } else {
                    assert!(result.unwrap_err().is::<tokio::time::error::Elapsed>());
                    assert_eq!(start.elapsed(), Duration::from_millis(2600));
                    assert_eq!(st.position, sign * 0.02);
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(start_paused = true)]
async fn flatten_once_private_fills_must_agree_with_partial_receipt() {
    let dir = temp_dir("partial_flatten_ws");
    let cfg = sample_config(&dir);
    for (first, next, valid) in [(0.01, 0.01, true), (0.02, 0.01, false), (0.03, 0.0, false)] {
        let api = MockVenueApi::new(50.0, (690.0, 690.2));
        {
            let mut st = api.state.lock();
            st.position = 0.04;
            st.first_ioc_receipt = Some(0.02);
            for size in [first, next] {
                if size > 0.0 {
                    let mut snap = late_fill();
                    let fill = &mut snap.new_fills[0];
                    fill.trade_id += st.ioc_drains.len() as i64;
                    fill.side = QuoteSide::Ask;
                    fill.size = size;
                    st.ioc_drains.push_back(snap);
                }
            }
        }
        let clock = ManualClock::new(START);
        let result = flatten_once_with_api(&cfg, &api, &clock, true).await;
        assert_eq!(api.state.lock().iocs, 1 + usize::from(valid));
        assert_eq!(result.is_ok(), valid);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(start_paused = true)]
async fn flatten_once_checks_private_evidence_again_before_retry() {
    let dir = temp_dir("flatten_retry");
    let cfg = sample_config(&dir);
    for snap in [
        PrivateDrainSnapshot::default(),
        PrivateDrainSnapshot {
            ws_ready: true,
            position: Some(0.0),
            ..Default::default()
        },
        PrivateDrainSnapshot {
            ws_ready: true,
            stream_lost_events: 1,
            ..Default::default()
        },
        late_fill(),
    ] {
        let api = MockVenueApi::new(50.0, (690.0, 690.2));
        {
            let mut st = api.state.lock();
            st.position = 0.04;
            st.first_ioc_receipt = Some(0.02);
            // Only expose this evidence after REST has confirmed the remainder.
            st.drain_after_reads = Some(((2, 3), snap));
        }
        let clock = ManualClock::new(START);
        let result = flatten_once_with_api(&cfg, &api, &clock, true).await;
        let st = api.state.lock();
        assert!(st.drain_after_reads.is_none());
        assert!(result.is_err());
        assert_eq!(st.iocs, 1);
    }
    let _ = std::fs::remove_dir_all(dir);
}
