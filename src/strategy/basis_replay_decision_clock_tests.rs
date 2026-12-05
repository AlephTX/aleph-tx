use super::*;

#[test]
fn orders_execute_on_arrival_and_intervening_quotes_do_not_create_entry_opportunities() {
    let mut cfg = base_same_kernel_cfg(1000, 1250);
    cfg.execution_latency.decision_interval_ms = std::num::NonZeroU64::new(250);
    cfg.execution_latency.primary_order_delay_ms = 10;
    // Only 1000 and 1250 are decision ticks. An IOC sent at 1000 must see 1010.
    let initial = mk_frame(1000, "99.99", "100", "100.20", "100.21");
    let arrival = mk_frame(1010, "101.00", "101.01", "100.20", "100.21");
    let opportunity = mk_frame(1110, "99.99", "100", "100.20", "100.21");
    let flat = mk_frame(1250, "100.00", "100.01", "100.00", "100.01");
    let frames = [initial, arrival, opportunity, flat];
    let report = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert_eq!(report.eval_ticks, 2);
    assert_eq!(report.delayed_order_misses, 1);
    assert_eq!(report.entries_filled, 0);
    let err =
        run_same_kernel_basis_replay(&cfg, &[frames[0].clone(), frames[3].clone()]).unwrap_err();
    assert!(err.to_string().contains("missing execution frame at 1010"));

    let mut stale = frames.clone();
    stale[1].primary.source_ms = 5;
    assert!(
        run_same_kernel_basis_replay(&cfg, &stale)
            .unwrap_err()
            .to_string()
            .contains("no fresh as-of")
    );
}

#[test]
fn incomplete_decision_or_drain_coverage_fails_closed() {
    let mut cfg = base_same_kernel_cfg(1000, 1500);
    cfg.execution_latency.decision_interval_ms = std::num::NonZeroU64::new(250);
    let frame = |t| mk_frame(t, "100", "100.01", "100", "100.01");
    let err =
        run_same_kernel_basis_replay(&cfg, &[frame(1000), frame(1300), frame(1500)]).unwrap_err();
    assert!(err.to_string().contains("missing decision frame at 1250"));
    let err = run_same_kernel_basis_replay(&cfg, &[frame(1000), frame(1250)]).unwrap_err();
    assert!(err.to_string().contains("coverage through terminal drain"));
    assert!(run_continuous_basis_replay(&cfg, &[frame(1000)]).is_err());

    let observed = [frame(1000), frame(1250), frame(1500), frame(1750)];
    cfg.window.drain_end_ms = 1750;
    let report = run_same_kernel_basis_replay(&cfg, &observed).unwrap();
    assert_eq!(report.terminal_drain_verified, Some(true));

    cfg.execution_latency.decision_interval_ms = None;
    let frozen = run_same_kernel_basis_replay(&cfg, &observed).unwrap();
    assert_eq!(frozen.terminal_drain_verified, None);
}
