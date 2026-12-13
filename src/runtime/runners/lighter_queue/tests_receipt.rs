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
