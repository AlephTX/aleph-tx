use super::super::causality_tests::base_same_kernel_cfg;
use super::*;

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn book(now_ms: u64, bid: &str, ask: &str, ask_sz: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(now_ms, now_ms, dec(bid), dec("50"), dec(ask), dec(ask_sz)).unwrap()
}

fn frame(now_ms: u64, p_bid: &str, p_ask: &str) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book(now_ms, p_bid, p_ask, "50"),
        hedge: book(now_ms, "100.20", "100.21", "50"),
        reference_oracle_px: None,
        regime: crate::strategy::kalman_basis::SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
    }
}

/// Entry buys the primary as an ALO at its bid (`99.99`) against a `100.20` hedge bid.
fn passive_cfg(wait_ms: u64, cancel_delay_ms: u64) -> BasisReplayConfig {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.cancel_delay_ms = cancel_delay_ms;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: wait_ms,
        ..Track02ExtensionsConfig::default()
    });
    cfg
}

fn passive(rep: &BasisReplayReport) -> PassiveLeg1Attribution {
    rep.passive_leg1.clone().expect("passive attribution")
}

#[test]
fn passive_alo_crossing_at_arrival_is_rejected_without_fill_or_fee() {
    let mut cfg = passive_cfg(500, 0);
    cfg.execution_latency.primary_order_delay_ms = 20;
    let frames = [
        frame(1_000, "99.99", "100.00"),
        frame(1_020, "99.98", "99.99"),
        frame(1_021, "99.98", "99.99"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.posted, 1);
    assert_eq!(p.rejected_crossing, 1);
    assert_eq!(p.filled_resting + p.filled_in_cancel_window, 0);
    assert_eq!(rep.entries_filled, 0);
    assert_eq!(rep.fees_usd, 0.0);
    assert_eq!(rep.terminal_inv_primary, 0.0);
}

#[test]
fn passive_alo_touch_equal_rests_and_strict_cross_fills_at_limit_with_maker_fee() {
    let cfg = passive_cfg(500, 0);
    let frames = [
        frame(1_000, "99.99", "100.00"),
        frame(1_100, "99.98", "99.99"),
        frame(1_200, "99.97", "99.98"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames[..2]).unwrap();
    assert_eq!(
        rep.entries_filled, 0,
        "touch-equal ask must not fill a resting buy"
    );
    assert_eq!(rep.terminal_inv_primary, 0.0);

    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!((p.posted, p.filled_resting), (1, 1));
    assert_eq!(rep.cancel_in_flight_toxic_fills, 0);
    assert_eq!(
        rep.entries_filled, 1,
        "Leg 2 Lighter IOC must hedge the maker fill"
    );
    let qty = rep.terminal_inv_primary;
    assert!(qty > 0.0);
    assert!((rep.terminal_inv_hedge + qty).abs() < 1e-9);
    assert!((rep.terminal_avg_cost_primary - 99.99).abs() < 1e-9);
    let maker_fee = qty * 99.99 * 0.30 / 10_000.0;
    assert!(
        (rep.fees_usd - maker_fee).abs() < 1e-9,
        "fees {}",
        rep.fees_usd
    );
    let saving = qty * 99.99 * (0.90 - 0.30) / 10_000.0;
    assert!((p.fee_saving_usd - saving).abs() < 1e-9);
}

#[test]
fn passive_alo_fill_inside_cancel_window_counts_toxic_and_still_hedges() {
    let cfg = passive_cfg(100, 200);
    let frames = [
        frame(1_000, "99.99", "100.00"),
        frame(1_100, "99.99", "100.00"),
        frame(1_200, "99.97", "99.98"),
        frame(1_400, "99.97", "99.98"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.filled_in_cancel_window, 1);
    assert_eq!(rep.cancel_in_flight_toxic_fills, 1);
    assert_eq!(rep.entries_filled, 1);
    assert!((rep.terminal_inv_hedge + rep.terminal_inv_primary).abs() < 1e-9);
    assert!(
        p.toxic_fill_markout_usd < 0.0,
        "a trade-through fill marks out adversely"
    );
}

#[test]
fn passive_alo_expiry_and_drain_cancel_without_fill_record_missed_notional() {
    let cfg = passive_cfg(100, 0);
    let frames = [
        frame(1_000, "99.99", "100.00"),
        frame(1_100, "99.99", "100.00"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    // The expired order re-arms on the same decision tick once the engine is idle again.
    assert_eq!((p.posted, p.expired_unfilled), (2, 1));
    assert!(p.missed_fill_notional_usd > 0.0);
    assert_eq!(rep.entries_filled, 0);

    let mut drain_cfg = passive_cfg(5_000, 0);
    drain_cfg.window.eval_end_ms = 1_050;
    let rep = run_same_kernel_basis_replay(&drain_cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!((p.drain_cancels, p.expired_unfilled), (1, 1));
    assert_eq!(rep.terminal_inv_primary, 0.0);
}

#[test]
fn zero_passive_wait_keeps_ioc_leg1_and_emits_no_passive_attribution() {
    let cfg = passive_cfg(0, 0);
    let frames = [
        frame(1_000, "99.99", "100.00"),
        frame(1_100, "99.99", "100.00"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert!(rep.passive_leg1.is_none());
    assert!(rep.terminal_drain_verified.is_none());
    assert_eq!(rep.entries_filled, 1, "pure IOC crosses the 100.00 ask");
    assert!((rep.terminal_avg_cost_primary - 100.00).abs() < 1e-9);
}

#[test]
fn passive_timeout_is_anchored_to_arrival_and_excludes_cancel_effective_time() {
    let cfg = passive_cfg(100, 100);
    for now_ms in [1_200, 1_250] {
        let rep = run_same_kernel_basis_replay(
            &cfg,
            &[
                frame(1_000, "99.99", "100.00"),
                frame(now_ms, "99.97", "99.98"),
            ],
        )
        .unwrap();
        let p = passive(&rep);
        assert_eq!(p.expired_unfilled, 1);
        assert_eq!(p.filled_resting + p.filled_in_cancel_window, 0);
        assert_eq!(rep.terminal_inv_primary, 0.0);
    }
}

#[test]
fn passive_resting_order_does_not_fill_on_pre_arrival_exchange_evidence() {
    let mut cfg = passive_cfg(500, 0);
    cfg.execution_latency.primary_order_delay_ms = 20;
    let mut late_quote = frame(1_100, "99.97", "99.98");
    late_quote.primary.source_ms = 1_019;
    let report = run_same_kernel_basis_replay(
        &cfg,
        &[
            frame(1_000, "99.99", "100.00"),
            frame(1_020, "99.99", "100.00"),
            late_quote,
        ],
    )
    .unwrap();
    assert_eq!(report.terminal_inv_primary, 0.0);
    assert_eq!(passive(&report).filled_resting, 0);
}

#[test]
fn passive_partial_fills_hedge_cumulative_quantity_once_the_remainder_is_terminal() {
    let mut cfg = passive_cfg(100, 200);
    cfg.execution_latency.hedge_order_delay_ms = 50;
    let mut first_partial = frame(1_050, "99.97", "99.98");
    first_partial.primary = book(1_050, "99.97", "99.98", "0.2");
    let mut duplicate = first_partial.clone();
    duplicate.now_ms = 1_075;
    let mut cancel_partial = frame(1_200, "99.97", "99.98");
    cancel_partial.primary = book(1_200, "99.97", "99.98", "0.3");
    let frames = [
        frame(1_000, "99.99", "100.00"),
        first_partial,
        duplicate,
        cancel_partial,
        frame(1_300, "99.99", "100.00"),
        frame(1_350, "99.99", "100.00"),
    ];
    let pending = run_same_kernel_basis_replay(&cfg, &frames[..4]).unwrap();
    assert_eq!(pending.entries_filled, 0);
    assert_eq!(pending.terminal_inv_primary, 0.5);
    assert_eq!(pending.terminal_inv_hedge, 0.0);

    let terminal = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&terminal);
    assert_eq!((p.filled_resting, p.filled_in_cancel_window), (1, 1));
    assert_eq!(terminal.entries_filled, 1);
    assert_eq!(terminal.terminal_inv_primary, 0.5);
    assert_eq!(terminal.terminal_inv_hedge, -0.5);
    assert!((terminal.fees_usd - 0.5 * 99.99 * 0.30 / 10_000.0).abs() < 1e-12);
}

#[test]
fn passive_edge_floor_is_net_of_entry_and_exit_fees() {
    let mut cfg = passive_cfg(500, 0);
    cfg.track02_extensions
        .as_mut()
        .unwrap()
        .leg1_passive_cancel_edge_floor_bps = Some(0.0);
    let mut adverse_hedge = frame(1_100, "99.99", "100.00");
    adverse_hedge.hedge = book(1_100, "100.00", "100.01", "50");
    // Roughly +1 bp gross vs a 1.2 bp passive round-trip fee.
    let rep = run_same_kernel_basis_replay(&cfg, &[frame(1_000, "99.99", "100.00"), adverse_hedge])
        .unwrap();
    let p = passive(&rep);
    assert_eq!(p.edge_floor_cancels, 1);
    assert_eq!(p.expired_unfilled, 1);
    assert_eq!(rep.fees_usd, 0.0);
}

#[test]
fn passive_drain_requires_cutoff_coverage_and_effective_cancel() {
    let mut cfg = passive_cfg(5_000, 100);
    cfg.window.eval_end_ms = 1_050;
    cfg.window.drain_end_ms = 1_200;
    let frames = [
        frame(1_000, "99.99", "100.00"),
        frame(1_100, "99.99", "100.00"),
        frame(1_200, "99.99", "100.00"),
    ];
    let pending = run_same_kernel_basis_replay(&cfg, &frames[..2]).unwrap();
    assert_eq!(pending.terminal_drain_verified, Some(false));
    let completed = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert_eq!(completed.terminal_drain_verified, Some(true));
    assert_eq!(passive(&completed).drain_cancels, 1);
}

#[test]
fn passive_entry_cannot_silently_fall_back_to_legacy_or_use_the_hedge_first() {
    let mut cfg = passive_cfg(100, 100);
    let frames = [frame(1_000, "99.99", "100.00")];
    let error = run_continuous_basis_replay(&cfg, &frames).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("requires the same-kernel evaluator")
    );
    cfg.execution_latency.sequential_first_leg = PairedLeg::Hedge;
    let error = run_same_kernel_basis_replay(&cfg, &frames).unwrap_err();
    assert!(error.to_string().contains("the primary venue first"));
}
