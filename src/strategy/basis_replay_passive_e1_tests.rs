use super::super::causality_tests::base_same_kernel_cfg;
use super::*;

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn book_with_sizes(
    now_ms: u64,
    bid: &str,
    bid_sz: &str,
    ask: &str,
    ask_sz: &str,
) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(now_ms, now_ms, dec(bid), dec(bid_sz), dec(ask), dec(ask_sz))
        .unwrap()
}

fn frame_with_primary(
    now_ms: u64,
    p_bid: &str,
    p_bid_sz: &str,
    p_ask: &str,
    p_ask_sz: &str,
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book_with_sizes(now_ms, p_bid, p_bid_sz, p_ask, p_ask_sz),
        hedge: book_with_sizes(now_ms, "100.20", "50", "100.21", "50"),
        reference_oracle_px: None,
        regime: crate::strategy::kalman_basis::SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    }
}

fn passive(rep: &BasisReplayReport) -> PassiveLeg1Attribution {
    rep.passive_leg1.clone().expect("passive attribution")
}

#[test]
fn passive_queue_ahead_fraction_depletes_arrival_depth_before_filling() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_queue_ahead_fraction: 1.0,
        ..Track02ExtensionsConfig::default()
    });

    // Entry rests at 99.99 (qty 1.0) behind 0.6 bid queue ahead.
    let frames = [
        frame_with_primary(1_000, "99.99", "0.6", "100.00", "50"),
        // Crosses with 0.4: only depletes queue_ahead from 0.6 -> 0.2, 0 filled.
        frame_with_primary(1_050, "99.97", "50", "99.98", "0.4"),
        // Crosses with 0.5: depletes remaining 0.2, fills 0.3.
        frame_with_primary(1_100, "99.97", "50", "99.98", "0.5"),
        frame_with_primary(1_501, "99.99", "50", "100.00", "50"),
        frame_with_primary(1_502, "99.99", "50", "100.00", "50"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.filled_resting, 1);
    assert!((rep.terminal_inv_primary - 0.3).abs() < 1e-9);
    assert!((rep.terminal_inv_hedge - (-0.3)).abs() < 1e-9);
}

#[test]
fn passive_partial_fill_cancel_anchors_at_notification_delay_not_match_frame() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.cancel_delay_ms = 200;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 2_000,
        leg1_passive_cancel_on_partial_fill: true,
        leg1_passive_fill_notification_delay_ms: 250,
        ..Track02ExtensionsConfig::default()
    });

    let frames = [
        frame_with_primary(1_000, "99.99", "50", "100.00", "50"),
        // Partial fill 0.3 at t=1_050 -> notif arrives at 1_300, cancel effective at 1_500.
        frame_with_primary(1_050, "99.97", "50", "99.98", "0.3"),
        // Cross at 1_200 (before cancel_requested=1_300) -> still resting, NOT cancel_in_flight.
        frame_with_primary(1_200, "99.97", "50", "99.98", "0.2"),
        frame_with_primary(1_300, "99.99", "50", "100.00", "50"),
        // Cross at 1_400 (between cancel_requested=1_300 and effective=1_500) -> toxic in-flight.
        frame_with_primary(1_400, "99.97", "50", "99.98", "0.1"),
        // Cancel observed at 1_501, but last_fill=1_400 + 250ms notif lag => hedge at 1_650.
        frame_with_primary(1_501, "99.99", "50", "100.00", "50"),
        frame_with_primary(1_650, "99.99", "50", "100.00", "50"),
    ];
    let before_notif = run_same_kernel_basis_replay(&cfg, &frames[..6]).unwrap();
    assert_eq!(before_notif.entries_filled, 0);
    assert!((before_notif.terminal_inv_primary - 0.6).abs() < 1e-9);
    assert_eq!(before_notif.terminal_inv_hedge, 0.0);

    let terminal = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&terminal);
    assert_eq!(p.partial_fill_cancels, 1);
    assert_eq!((p.filled_resting, p.filled_in_cancel_window), (2, 1));
    assert_eq!(terminal.entries_filled, 1);
    assert!((terminal.terminal_inv_hedge - (-0.6)).abs() < 1e-9);
}

#[test]
fn passive_fill_notification_delay_defers_leg2_hedge_dispatch() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.execution_latency.hedge_order_delay_ms = 50;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 1_000,
        leg1_passive_fill_notification_delay_ms: 250,
        ..Track02ExtensionsConfig::default()
    });

    let frames = [
        frame_with_primary(1_000, "99.99", "50", "100.00", "50"),
        frame_with_primary(1_050, "99.97", "50", "99.98", "5.0"),
        frame_with_primary(1_299, "99.99", "50", "100.00", "50"),
        frame_with_primary(1_300, "99.99", "50", "100.00", "50"),
        frame_with_primary(1_350, "99.99", "50", "100.00", "50"),
    ];
    let pre_notif = run_same_kernel_basis_replay(&cfg, &frames[..3]).unwrap();
    assert_eq!(pre_notif.entries_filled, 0);
    assert!(pre_notif.terminal_inv_primary > 0.0);
    assert_eq!(pre_notif.terminal_inv_hedge, 0.0);

    let hedged = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert_eq!(hedged.entries_filled, 1);
    assert!((hedged.terminal_inv_hedge + hedged.terminal_inv_primary).abs() < 1e-9);
    assert!(hedged.terminal_inv_hedge < 0.0);
}

#[test]
fn passive_coarse_gap_spanning_admission_and_cancel_effective_skips_post_cancel_fill() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.cancel_delay_ms = 200;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 100,
        ..Track02ExtensionsConfig::default()
    });

    // Order enters at 1_000, cancel requested at 1_100 (effective at 1_300).
    // Coarse frame jumps straight to 1_400 (> 1_300) with a crossing ask: must skip fill.
    let frames = [
        frame_with_primary(1_000, "99.99", "50", "100.00", "50"),
        frame_with_primary(1_100, "99.99", "50", "100.00", "50"),
        frame_with_primary(1_400, "99.97", "50", "99.98", "50"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.filled_resting + p.filled_in_cancel_window, 0);
    assert_eq!(p.expired_unfilled, 1);
    assert_eq!(rep.terminal_inv_primary, 0.0);
}

#[test]
fn lighter_standard_hedge_budget_returns_outer_budget_without_double_counting() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.execution_latency.hedge_order_budget = Some(
        crate::strategy::basis_replay::ReplayLegBudgetConfig::LighterStandard(
            crate::strategy::basis_replay::LighterStandardLegBudgetConfig::default(),
        ),
    );
    let (_primary, hedge) =
        crate::strategy::basis_replay::same_kernel_helpers::build_same_kernel_budgets(&cfg, None)
            .unwrap();
    assert!(
        hedge.is_some(),
        "default LighterStandard hedge budget must not return None"
    );
    let session = crate::strategy::basis_replay::same_kernel::SameKernelSession::new_with_budgets(
        &cfg, None, 0,
    )
    .unwrap();
    assert!(session.hedge_budget.is_some());
    assert!(
        !session.engine.config().lighter_budget.enforced,
        "engine internal lighter_budget must disable double-counting when outer hedge_budget is active"
    );
}

#[test]
fn passive_held_book_does_not_double_deplete_queue_ahead() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_queue_ahead_fraction: 1.0,
        ..Track02ExtensionsConfig::default()
    });

    let entry = frame_with_primary(1_000, "99.99", "0.6", "100.00", "50");
    let crossing = frame_with_primary(1_050, "99.97", "50", "99.98", "0.4");
    let mut held = crossing.clone();
    held.now_ms = 1_060;
    let rep = run_same_kernel_basis_replay(&cfg, &[entry, crossing, held]).unwrap();
    assert_eq!(rep.terminal_inv_primary, 0.0);
    assert_eq!(passive(&rep).filled_resting, 0);
}

#[test]
fn passive_distinct_crossing_snapshots_deplete_queue_then_fill() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_queue_ahead_fraction: 1.0,
        ..Track02ExtensionsConfig::default()
    });

    let entry = frame_with_primary(1_000, "99.99", "0.6", "100.00", "50");
    let cross1 = frame_with_primary(1_050, "99.97", "50", "99.98", "0.4");
    let cross2 = frame_with_primary(1_060, "99.97", "50", "99.98", "0.4");
    let rep = run_same_kernel_basis_replay(&cfg, &[entry, cross1, cross2]).unwrap();
    assert!((rep.terminal_inv_primary - 0.2).abs() < 1e-9);
}

#[test]
fn passive_delayed_admission_initializes_queue_from_pre_arrival_book() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.primary_order_delay_ms = 50;
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_queue_ahead_fraction: 1.0,
        ..Track02ExtensionsConfig::default()
    });

    // At 1000ms order submitted (arrives at 1050ms). Book at 1040ms (pre-arrival) has 0.6 bid queue.
    // Book at 1080ms (post-arrival resolution) has 0.0 bid depth at 99.99 and asks crossing 0.4.
    // Queue must initialize from the 1040ms pre-arrival book (0.6 > 0.4), leaving 0 own fill!
    let mut pre = frame_with_primary(1_040, "99.99", "0.6", "100.00", "50");
    pre.primary.source_ms = 1_040;
    let mut post_admit = frame_with_primary(1_080, "99.97", "50", "99.98", "0.4");
    post_admit.primary.source_ms = 1_080;
    let rep = run_same_kernel_basis_replay(
        &cfg,
        &[
            frame_with_primary(1_000, "99.99", "0.6", "100.00", "50"),
            pre,
            post_admit,
        ],
    )
    .unwrap();
    assert_eq!(rep.terminal_inv_primary, 0.0);
    assert_eq!(passive(&rep).filled_resting, 0);
}

#[test]
fn tracks_cross_frame_queue_depletion_diagnostic() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_queue_ahead_fraction: 1.0,
        ..Track02ExtensionsConfig::default()
    });
    let mut c1 = frame_with_primary(1_050, "99.97", "50", "99.98", "0.2");
    c1.primary.source_ms = 1_050;
    let mut c2 = frame_with_primary(1_060, "99.97", "50", "99.98", "0.2");
    c2.primary.source_ms = 1_060;
    let rep = run_same_kernel_basis_replay(
        &cfg,
        &[
            frame_with_primary(1_000, "99.99", "0.6", "100.00", "50"),
            c1,
            c2,
        ],
    )
    .unwrap();
    let p = passive(&rep);
    assert_eq!(p.total_queue_depletion_events, 2);
    assert_eq!(p.cross_frame_queue_depletion_events, 1);
}

fn frame_two_leg(
    now_ms: u64,
    p_bid: &str,
    p_ask: &str,
    h_bid: &str,
    h_ask: &str,
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book_with_sizes(now_ms, p_bid, "50", p_ask, "50"),
        hedge: book_with_sizes(now_ms, h_bid, "50", h_ask, "50"),
        reference_oracle_px: None,
        regime: crate::strategy::kalman_basis::SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    }
}

#[test]
fn passive_exit_fills_at_maker_fee_and_hedges_zero_residual() {
    let mut cfg = base_same_kernel_cfg(1_000, 3_000);
    cfg.core.entry_bp = 5.0;
    cfg.core.exit_bp = 0.0;
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.core.primary_entry_fee_bps = 0.0;
    cfg.core.primary_exit_fee_bps = 2.25;
    cfg.primary_taker_fee_bps = 2.25;
    cfg.primary_maker_fee_bps = Some(0.0);
    cfg.hedge_taker_fee_bps = 0.0;
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.execution_latency.roundtrip_fee_bps = Some(0.0);
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_exit_wait_ms: 500,
        leg1_passive_cancel_edge_floor_bps: Some(0.5),
        leg1_passive_queue_ahead_fraction: 0.0,
        ..Track02ExtensionsConfig::default()
    });

    // t=1000: Entry rests Bid @100.00 vs Hedge Bid @100.10 (+10bp).
    // t=1050: Primary crosses below 100.00 (ask 99.99) -> passive entry fills +1.0, Leg2 sells @100.10.
    // t=1150: Exit triggers Sell ALO @100.05 vs Hedge Ask @100.00 (+5bp).
    // t=1200: Primary rallies above 100.05 (bid 100.06) -> passive exit fills -1.0 at 0bp maker fee!
    let frames = [
        frame_two_leg(1_000, "100.00", "100.02", "100.10", "100.12"),
        frame_two_leg(1_050, "99.97", "99.99", "100.10", "100.12"),
        frame_two_leg(1_150, "100.03", "100.05", "99.98", "100.00"),
        frame_two_leg(1_200, "100.06", "100.08", "99.98", "100.00"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.exits_passive_maker, 1);
    assert_eq!(p.exits_taker_ioc, 0);
    assert!((rep.fees_usd - 0.0).abs() < 1e-9);
    assert!((rep.terminal_inv_primary - 0.0).abs() < 1e-9);
    assert!((rep.terminal_inv_hedge - 0.0).abs() < 1e-9);

    // A shared-account live profile enters by IOC and can still exit at the maker fee.
    cfg.track02_extensions
        .as_mut()
        .unwrap()
        .leg1_passive_wait_ms = 0;
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert_eq!(passive(&rep).exits_passive_maker, 1);
    assert!(rep.fees_usd > 0.0);
    assert!(rep.terminal_inv_primary.abs() < 1e-9);
    assert!(rep.terminal_inv_hedge.abs() < 1e-9);
}

#[test]
fn passive_exit_cancels_on_adverse_hedge_jump_and_handles_partial_plus_timeout_ioc() {
    let mut cfg = base_same_kernel_cfg(1_000, 70_000);
    cfg.core.entry_bp = 5.0;
    cfg.core.exit_bp = 0.0;
    cfg.core.max_hold_ms = 60_000;
    cfg.core.max_primary_book_age_ms = 120_000;
    cfg.core.max_hedge_book_age_ms = 120_000;
    cfg.core.clip_usd = 100.0;
    cfg.core.max_order_usd = 100.0;
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.core.primary_entry_fee_bps = 0.0;
    cfg.core.primary_exit_fee_bps = 2.25;
    cfg.primary_taker_fee_bps = 2.25;
    cfg.primary_maker_fee_bps = Some(0.0);
    cfg.hedge_taker_fee_bps = 0.0;
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.execution_latency.roundtrip_fee_bps = Some(0.0);
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_exit_wait_ms: 500,
        leg1_passive_cancel_edge_floor_bps: Some(0.5),
        leg1_passive_queue_ahead_fraction: 0.0,
        leg1_passive_cancel_on_partial_fill: true,
        ..Track02ExtensionsConfig::default()
    });

    // t=1000..1050: Fill entry +1.0 @100.00 / -1.0 @100.10.
    // t=1150: Partial exit rests Sell ALO @100.05 vs Hedge Ask @100.00.
    // t=1200: Partial fill of 0.4 via limited bid depth 100.06, Hedge Ask jumps +15bp to 100.20 at t=1250
    // (if any remainder stayed un-cancelled, adverse basis cancels it via EdgeFloor!).
    // t=62_000 (>1050 + 60_000 max_hold_ms): timeout forces Taker IOC for remaining 0.6 at 2.25bp!
    let mut part = frame_two_leg(1_200, "100.06", "100.08", "99.98", "100.00");
    part.primary = book_with_sizes(1_200, "100.06", "0.4", "100.08", "50");
    let frames = [
        frame_two_leg(1_000, "100.00", "100.02", "100.10", "100.12"),
        frame_two_leg(1_050, "99.97", "99.99", "100.10", "100.12"),
        frame_two_leg(1_150, "100.03", "100.05", "99.98", "100.00"),
        part,
        frame_two_leg(1_250, "100.03", "100.05", "100.18", "100.20"),
        frame_two_leg(62_000, "100.03", "100.05", "100.18", "100.20"),
        frame_two_leg(62_050, "100.03", "100.05", "100.18", "100.20"),
        frame_two_leg(62_100, "100.03", "100.05", "100.18", "100.20"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.exits_passive_maker, 1);
    assert_eq!(p.exits_taker_ioc, 1);
    // Remaining 0.6 * 100.03 * 2.25bps > 0 confirms timeout IOC exit charged taker fee!
    assert!(rep.fees_usd > 0.01);
    assert!((rep.terminal_inv_primary - 0.0).abs() < 1e-9);
    assert!((rep.terminal_inv_hedge - 0.0).abs() < 1e-9);

    // Separate check: pure adverse hedge jump (+15bp) before any fill triggers edge_floor_cancels!
    let frames_adv = [
        frame_two_leg(1_000, "100.00", "100.02", "100.10", "100.12"),
        frame_two_leg(1_050, "99.97", "99.99", "100.10", "100.12"),
        frame_two_leg(1_150, "100.03", "100.05", "99.98", "100.00"),
        frame_two_leg(1_200, "100.03", "100.05", "100.18", "100.20"),
        frame_two_leg(62_000, "100.03", "100.05", "100.18", "100.20"),
        frame_two_leg(62_050, "100.03", "100.05", "100.18", "100.20"),
        frame_two_leg(62_100, "100.03", "100.05", "100.18", "100.20"),
    ];
    let rep_adv = run_same_kernel_basis_replay(&cfg, &frames_adv).unwrap();
    let p_adv = passive(&rep_adv);
    assert!(p_adv.edge_floor_cancels >= 1);
    assert_eq!(p_adv.exits_taker_ioc, 1);
    assert!((rep_adv.terminal_inv_primary - 0.0).abs() < 1e-9);
}

#[test]
fn aepe_hold_path_fills_maker_and_syncs_basis_core() {
    let mut cfg = base_same_kernel_cfg(1_000, 5_000);
    cfg.core.entry_bp = 5.0;
    cfg.core.exit_bp = 0.0;
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.core.primary_entry_fee_bps = 0.0;
    cfg.core.primary_exit_fee_bps = 2.25;
    cfg.primary_taker_fee_bps = 2.25;
    cfg.primary_maker_fee_bps = Some(0.0);
    cfg.hedge_taker_fee_bps = 0.0;
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.execution_latency.roundtrip_fee_bps = Some(2.25);
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_exit_wait_ms: 2_500,
        leg1_early_passive_exit_bp: Some(-0.5),
        leg1_passive_cancel_edge_floor_bps: Some(1.0),
        leg1_passive_queue_ahead_fraction: 0.0,
        ..Track02ExtensionsConfig::default()
    });

    // t=1150: p_bid=100.00, p_ask=100.06, h_ask=100.05 -> close_edge=-5bp (<0 exit_bp -> Hold),
    // passive_exit_edge at p_ask=100.06 vs h_ask=100.05 = +1bp (>= early_bp=-0.5bp) -> AEPE ALO!
    let frames = [
        frame_two_leg(1_000, "100.00", "100.02", "100.10", "100.12"),
        frame_two_leg(1_050, "99.97", "99.99", "100.10", "100.12"),
        frame_two_leg(1_150, "100.00", "100.06", "100.04", "100.05"),
        frame_two_leg(1_200, "100.07", "100.09", "100.04", "100.05"),
        frame_two_leg(1_300, "100.07", "100.09", "100.04", "100.05"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.exits_passive_maker, 1);
    assert_eq!(p.exits_taker_ioc, 0);
    assert!((rep.fees_usd - 0.0).abs() < 1e-9);
    assert!((rep.terminal_inv_primary - 0.0).abs() < 1e-9);
    assert!((rep.terminal_inv_hedge - 0.0).abs() < 1e-9);
}

#[test]
fn aepe_unfilled_expiry_hands_off_to_exit_pair_ioc_bypassing_cooldown() {
    let mut cfg = base_same_kernel_cfg(1_000, 6_000);
    cfg.core.entry_bp = 5.0;
    cfg.core.exit_bp = 0.0;
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.core.primary_entry_fee_bps = 0.0;
    cfg.core.primary_exit_fee_bps = 2.25;
    cfg.primary_taker_fee_bps = 2.25;
    cfg.primary_maker_fee_bps = Some(0.0);
    cfg.hedge_taker_fee_bps = 0.0;
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.execution_latency.roundtrip_fee_bps = Some(2.25);
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_exit_wait_ms: 200,
        leg1_early_passive_exit_bp: Some(-0.5),
        leg1_passive_cancel_edge_floor_bps: Some(1.0),
        leg1_passive_queue_ahead_fraction: 0.0,
        ..Track02ExtensionsConfig::default()
    });

    // t=1150: AEPE rests @100.06 (expires unfilled at t=1350 -> sets 3000ms cooldown to t=4350).
    // t=1450 (inside cooldown): close_edge=+5bp >= 0.0 triggers ExitPairIoc immediately bypassing cooldown!
    let frames = [
        frame_two_leg(1_000, "100.00", "100.02", "100.10", "100.12"),
        frame_two_leg(1_050, "99.97", "99.99", "100.10", "100.12"),
        frame_two_leg(1_150, "100.00", "100.06", "100.04", "100.05"),
        frame_two_leg(1_360, "100.00", "100.06", "100.04", "100.05"),
        frame_two_leg(1_450, "100.05", "100.07", "99.98", "100.00"),
        frame_two_leg(1_500, "100.05", "100.07", "99.98", "100.00"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.exits_passive_maker, 0);
    assert_eq!(p.exits_taker_ioc, 1);
    assert!(rep.fees_usd > 0.02);
    assert!((rep.terminal_inv_primary - 0.0).abs() < 1e-9);
}

#[test]
fn aepe_cancels_on_drain_and_keeps_conservative_entry_fee_gate() {
    let seq_cfg = crate::strategy::sequential_basis::EntropyLighterConfig {
        entropy_entry_fee_bps: 0.0,
        entropy_exit_fee_bps: 2.25,
        entropy_maker_fee_bps: Some(0.0),
        lighter_entry_fee_bps: 0.0,
        lighter_exit_fee_bps: 0.0,
        track02_extensions: Some(Track02ExtensionsConfig {
            leg1_passive_wait_ms: 500,
            leg1_passive_exit_wait_ms: 2_500,
            leg1_early_passive_exit_bp: Some(0.0),
            ..Track02ExtensionsConfig::default()
        }),
        ..Default::default()
    };
    assert!((seq_cfg.passive_leg1_roundtrip_fee_bps() - 2.25).abs() < 1e-9);

    let mut cfg = base_same_kernel_cfg(1_000, 1_300);
    cfg.window.drain_end_ms = 2_000;
    cfg.core.entry_bp = 5.0;
    cfg.core.exit_bp = 0.0;
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.core.primary_entry_fee_bps = 0.0;
    cfg.core.primary_exit_fee_bps = 2.25;
    cfg.primary_taker_fee_bps = 2.25;
    cfg.primary_maker_fee_bps = Some(0.0);
    cfg.hedge_taker_fee_bps = 0.0;
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.execution_latency.drain_flatten_positions = true;
    cfg.execution_latency.roundtrip_fee_bps = Some(2.25);
    cfg.track02_extensions = seq_cfg.track02_extensions.map(|mut e| {
        e.leg1_passive_cancel_edge_floor_bps = Some(1.0);
        e
    });
    let frames = [
        frame_two_leg(1_000, "100.00", "100.02", "100.10", "100.12"),
        frame_two_leg(1_050, "99.97", "99.99", "100.10", "100.12"),
        frame_two_leg(1_150, "100.00", "100.06", "100.04", "100.05"),
        frame_two_leg(1_350, "100.00", "100.06", "100.04", "100.05"),
        frame_two_leg(1_450, "100.00", "100.06", "100.04", "100.05"),
        frame_two_leg(1_600, "100.00", "100.06", "100.04", "100.05"),
        frame_two_leg(1_800, "100.00", "100.06", "100.04", "100.05"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert!(p.drain_cancels >= 1);
    assert!((rep.terminal_inv_primary + rep.terminal_inv_hedge).abs() < 1e-9);
    assert!((rep.terminal_inv_primary - 0.0).abs() < 1e-9);
    assert!((rep.terminal_inv_hedge - 0.0).abs() < 1e-9);
}

#[test]
fn causal_delta_pessimistic_depletion_preserves_queue_and_partial_refresh() {
    // Direct unit check: consuming 0.6 out of 1.0 then seeing displayed size tick to 1.01
    // (or drop by 0.1 to 0.9) retains monotonic residual consumption under CausalDeltaPessimistic.
    let mut leg = LegSideDepletion::with_mode(BookDepletionMode::CausalDeltaPessimistic);
    let lvl0 = vec![(dec("100.00"), dec("1.0"))];
    assert_eq!(
        leg.sync_and_remaining(&lvl0),
        vec![(dec("100.00"), dec("1.0"))]
    );
    leg.record_fill(&lvl0, dec("0.6"));
    // +0.01 size refresh must NOT wipe 0.6 prior consumption: remaining = 1.01 - 0.6 = 0.41.
    assert_eq!(
        leg.sync_and_remaining(&[(dec("100.00"), dec("1.01"))]),
        vec![(dec("100.00"), dec("0.41"))]
    );
    // Size drop of 0.21 (1.01 -> 0.80) absorbs 0.21 of prior 0.60 consumption -> consumed'=0.39, rem=0.41.
    assert_eq!(
        leg.sync_and_remaining(&[(dec("100.00"), dec("0.80"))]),
        vec![(dec("100.00"), dec("0.41"))]
    );

    // Same-kernel passive replay: two distinct snapshots showing the SAME unchanged crossing
    // ask (0.4) must NOT double-deplete a 0.6 queue-ahead under CausalDeltaPessimistic.
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.execution_latency.cancel_delay_ms = 0;
    cfg.execution_latency.book_depletion_mode = BookDepletionMode::CausalDeltaPessimistic;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_queue_ahead_fraction: 1.0,
        ..Track02ExtensionsConfig::default()
    });
    let entry = frame_with_primary(1_000, "99.99", "0.6", "100.00", "50");
    let cross1 = frame_with_primary(1_050, "99.97", "50", "99.98", "0.4");
    let cross2 = frame_with_primary(1_060, "99.97", "50", "99.98", "0.4");
    let rep = run_same_kernel_basis_replay(&cfg, &[entry, cross1, cross2]).unwrap();
    assert_eq!(rep.terminal_inv_primary, 0.0);
    assert_eq!(passive(&rep).filled_resting, 0);
}
