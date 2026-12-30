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
        fx_quote: None,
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
fn episode_ledger_attributes_inflight_fill_and_funding_visible_after_close() {
    use super::same_kernel_episodes::{
        EntryLiquidity, EpisodeLedgerStatus, EpisodeOutcome, EpisodePath,
    };

    let mut cfg = passive_cfg(100, 200);
    cfg.window.eval_end_ms = 1_800;
    cfg.execution_latency.episode_ledger = true;
    let slot = 1_300;
    let mut frames = vec![
        frame(1_000, "99.99", "100.00"),
        frame(1_100, "99.99", "100.00"),
        frame(1_160, "99.97", "99.98"),
        frame(slot, "99.98", "99.99"),
        frame(1_400, "100.22", "100.23"),
        frame(1_800, "100.22", "100.23"),
        frame(2_000, "100.22", "100.23"),
    ];
    frames[2].primary.source_ms = 1_120;
    for f in &mut frames {
        f.funding_clock = Some(FundingClockSample {
            next_settlement_ms: if f.now_ms < slot { slot } else { 2_200 },
            ..Default::default()
        });
    }
    for (leg, rate) in [(0, "0.0002"), (1, "0.00005")] {
        frames[5].leg_settlements[leg].push(LegSettledFunding {
            at_ms: slot,
            rate: dec(rate),
            oracle_price: dec("100"),
            settlement_currency: "USDC".into(),
            pricing_basis: "public_ledger".into(),
            witness: None,
        });
    }
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert_eq!(rep.terminal_drain_verified, Some(true));
    let trace = rep.episode_ledger.as_ref().unwrap();
    assert_eq!(trace.status, EpisodeLedgerStatus::Reconciled);
    assert_eq!(trace.episodes.len(), 1);
    let episode = &trace.episodes[0];
    assert_eq!(episode.decision_ms, 1_000);
    assert_eq!(episode.terminal_ms, 1_400);
    assert_eq!(episode.outcome, EpisodeOutcome::Paired);
    assert_eq!(episode.first_fill_venue_ms, Some(1_120));
    assert_eq!(episode.first_fill_observed_ms, Some(1_160));
    let cancel = episode.first_cancel_window_fill.unwrap();
    assert_eq!(cancel.cancel_requested_ms, 1_100);
    assert_eq!(cancel.cancel_effective_ms, slot);
    assert_eq!(episode.cancel_window_fill_events, 1);
    assert_eq!(
        episode
            .comparable_primary_entry_fill
            .as_ref()
            .unwrap()
            .liquidity,
        EntryLiquidity::Maker,
    );
    assert!(episode.realized_funding_usd < 0.0);
    assert_eq!(
        episode.realized_funding_usd,
        rep.funding_attribution
            .as_ref()
            .unwrap()
            .realized_funding_net_usd
    );
    assert_eq!(episode.realized_pnl_usd, rep.realized_pnl_usd);
    assert_eq!(episode.fees_usd, rep.fees_usd);
    assert_eq!(episode.gross_turnover_usd, rep.traded_notional_usd);
    assert_eq!(
        trace.decision_path[0].path,
        EpisodePath::FlatEntryDispatched
    );
    assert!(matches!(
        trace.decision_path[1].path,
        EpisodePath::PriorEpisodeActive {
            blocked_by_decision_ms: 1_000
        }
    ));

    cfg.execution_latency.episode_ledger = false;
    let legacy_json =
        serde_json::to_value(run_same_kernel_basis_replay(&cfg, &frames).unwrap()).unwrap();
    assert!(
        !legacy_json
            .as_object()
            .unwrap()
            .contains_key("episode_ledger")
    );
    let mut stripped = serde_json::to_value(rep).unwrap();
    stripped.as_object_mut().unwrap().remove("episode_ledger");
    assert_eq!(legacy_json, stripped);
}

#[test]
fn episode_ledger_records_a_zero_cash_unfilled_entry() {
    use super::same_kernel_episodes::{EpisodeLedgerStatus, EpisodeOutcome};

    let mut cfg = passive_cfg(100, 200);
    cfg.window.eval_end_ms = 1_100;
    cfg.execution_latency.episode_ledger = true;
    let frames = [
        frame(1_000, "99.99", "100.00"),
        frame(1_100, "99.99", "100.00"),
        frame(1_300, "99.99", "100.00"),
        frame(1_301, "99.99", "100.00"),
        frame(2_000, "99.99", "100.00"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let trace = rep.episode_ledger.unwrap();
    assert_eq!(trace.status, EpisodeLedgerStatus::Reconciled);
    let [episode] = trace.episodes.as_slice() else {
        panic!("one opening attempt expected")
    };
    assert_eq!(episode.outcome, EpisodeOutcome::Unfilled);
    assert_eq!(episode.first_fill_venue_ms, None);
    assert_eq!(episode.terminal_ms, 1_301);
    assert_eq!(episode.gross_turnover_usd, 0.0);
    assert_eq!(episode.fees_usd, 0.0);
    assert_eq!(episode.realized_funding_usd, 0.0);
}

#[test]
fn episode_ledger_never_guesses_an_attribution_for_overlapping_openings() {
    use super::same_kernel_episodes::EpisodeLedgerStatus;

    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.execution_latency.episode_ledger = true;
    let rep = run_same_kernel_basis_replay(
        &cfg,
        &[
            frame(1_000, "99.99", "100.00"),
            frame(1_100, "99.99", "100.00"),
        ],
    )
    .unwrap();
    assert!(rep.entries_filled > 1);
    let trace = rep.episode_ledger.unwrap();
    assert_eq!(trace.status, EpisodeLedgerStatus::OverlappingOpenings);
    assert!(trace.episodes.is_empty());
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
        frame(1_101, "99.99", "100.00"),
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
fn passive_cancel_counts_a_cross_at_effective_ms_and_excludes_the_next_timestamp() {
    let cfg = passive_cfg(100, 100);
    for (cross_ms, expected_fills) in [(1_200, 1), (1_201, 0)] {
        let rep = run_same_kernel_basis_replay(
            &cfg,
            &[
                frame(1_000, "99.99", "100.00"),
                frame(1_100, "99.99", "100.00"),
                frame(cross_ms, "99.97", "99.98"),
            ],
        )
        .unwrap();
        let p = passive(&rep);
        assert_eq!(p.filled_in_cancel_window, expected_fills);
        assert_eq!(p.expired_unfilled, 1 - expected_fills);
    }
}

#[test]
fn sparse_frames_do_not_backdate_cancel_dispatch() {
    let cfg = passive_cfg(100, 100);
    let rep = run_same_kernel_basis_replay(
        &cfg,
        &[
            frame(1_000, "99.99", "100.00"),
            frame(1_150, "99.99", "100.00"),
            frame(1_225, "99.97", "99.98"),
        ],
    )
    .unwrap();
    assert_eq!(passive(&rep).filled_in_cancel_window, 1);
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
        frame(1_100, "99.99", "100.00"),
        cancel_partial,
        frame(1_301, "99.99", "100.00"),
        frame(1_351, "99.99", "100.00"),
    ];
    let pending = run_same_kernel_basis_replay(&cfg, &frames[..5]).unwrap();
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
    let mut after = adverse_hedge.clone();
    after.now_ms = 1_101;
    after.primary = book(1_101, "99.99", "100.00", "50");
    let rep = run_same_kernel_basis_replay(
        &cfg,
        &[frame(1_000, "99.99", "100.00"), adverse_hedge, after],
    )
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
    cfg.window.drain_end_ms = 1_201;
    let frames = [
        frame(1_000, "99.99", "100.00"),
        frame(1_100, "99.99", "100.00"),
        frame(1_201, "99.99", "100.00"),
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

const FEED_LAG_MS: u64 = 120;

/// The primary exchange publishes before local receipt; the hedge stays current.
fn lagged(now_ms: u64, p_bid: &str, p_ask: &str) -> BasisReplayFrame {
    lagged_by(now_ms, FEED_LAG_MS, p_bid, p_ask)
}

fn lagged_by(now_ms: u64, lag_ms: u64, p_bid: &str, p_ask: &str) -> BasisReplayFrame {
    let mut f = frame(now_ms, p_bid, p_ask);
    let src = now_ms - lag_ms;
    f.primary = book(src, p_bid, p_ask, "50");
    f.primary.receipt_ms = now_ms;
    f
}

fn lagged_cfg(wait_ms: u64, cancel_delay_ms: u64, order_delay_ms: u64) -> BasisReplayConfig {
    let mut cfg = passive_cfg(wait_ms, cancel_delay_ms);
    cfg.execution_latency.primary_order_delay_ms = order_delay_ms;
    cfg
}

#[test]
fn passive_admission_uses_the_book_at_exchange_arrival_not_the_stale_arrival_frame() {
    // T_arr = 1_050. The arrival frame shows exchange time 930; the book at 1_040 crosses 99.99.
    // The wait deadline also elapses before we see the rejection. That must not spend a cancel.
    let mut cfg = lagged_cfg(50, 0, 50);
    cfg.execution_latency.primary_order_budget = Some(ReplayLegBudgetConfig::LighterStandard(
        LighterStandardLegBudgetConfig::default(),
    ));
    let frames = [
        lagged(1_000, "99.99", "100.00"),
        lagged(1_050, "99.99", "100.00"),
        lagged(1_160, "99.98", "99.99"),
        lagged(1_180, "99.97", "99.98"),
    ];
    let mut session = same_kernel::SameKernelSession::new_with_budgets(&cfg, None, 0).unwrap();
    for frame in &frames {
        session.step_frame_with_gate(frame, None).unwrap();
    }
    assert_eq!(
        session
            .budget_for_leg(SequentialLeg::Entropy)
            .unwrap()
            .borrow_mut()
            .cancel_budget
            .as_mut()
            .unwrap()
            .used_weight(1_180),
        0
    );
    let (rep, _) = session.finalize_with_portfolio_stats().unwrap();
    let p = passive(&rep);
    assert_eq!(p.rejected_crossing, 1, "{p:?}");
    assert_eq!(p.admission_flipped_to_reject, 1);
    assert_eq!(p.filled_resting + p.filled_in_cancel_window, 0);
    assert_eq!(rep.terminal_inv_primary, 0.0);
}

#[test]
fn passive_admission_on_the_first_post_arrival_book_still_fills_on_that_frame() {
    let cfg = lagged_cfg(500, 0, 50);
    let frames = [
        lagged(1_000, "99.99", "100.00"),
        lagged(1_050, "99.99", "100.00"),
        lagged(1_160, "99.99", "100.00"),
        lagged(1_180, "99.97", "99.98"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(
        (p.admission_resolved_late, p.filled_resting),
        (1, 1),
        "{p:?}"
    );
    assert_eq!(rep.entries_filled, 1);
    assert!((rep.terminal_inv_hedge + rep.terminal_inv_primary).abs() < 1e-9);
}

#[test]
fn passive_fill_published_before_cancel_effect_counts_even_when_it_arrives_after_it() {
    // Arrival at local 1_000 (exchange 880) resolves at local 1_120. The 100 ms wait expires at
    // 1_100. Cancel timing is independent of admission, so E = 1_200.
    let cfg = lagged_cfg(100, 100, 0);
    let frames = [
        lagged(1_000, "99.99", "100.00"),
        lagged(1_100, "99.99", "100.00"),
        lagged(1_120, "99.99", "100.00"),
        lagged(1_200, "99.99", "100.00"),
        lagged(1_320, "99.97", "99.98"),
        lagged(1_321, "99.99", "100.00"),
    ];
    let pending = run_same_kernel_basis_replay(&cfg, &frames[..4]).unwrap();
    assert_eq!(pending.entries_filled, 0);
    assert_eq!(
        passive(&pending).expired_unfilled,
        0,
        "not terminal at local E"
    );

    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.cancels_requested_before_admission, 1);
    assert_eq!(p.filled_in_cancel_window, 1, "{p:?}");
    assert_eq!(p.fills_observed_after_cancel_effective, 1);
    assert!(p.toxic_fill_markout_usd < 0.0);
    assert_eq!(rep.entries_filled, 1);
    assert!((rep.terminal_inv_hedge + rep.terminal_inv_primary).abs() < 1e-9);
}

#[test]
fn passive_600ms_feed_lag_preserves_cancel_capacity_and_excludes_post_cancel_fill() {
    let mut cfg = lagged_cfg(500, 100, 0);
    cfg.window.eval_end_ms = 1_550;
    cfg.window.drain_end_ms = 2_250;
    cfg.execution_latency.primary_order_budget = Some(ReplayLegBudgetConfig::LighterStandard(
        LighterStandardLegBudgetConfig {
            window_ms: 200,
            ..Default::default()
        },
    ));
    let frames = [
        lagged_by(1_000, 600, "99.99", "100.00"),
        lagged_by(1_500, 600, "99.99", "100.00"),
        lagged_by(1_600, 600, "99.99", "100.00"),
        lagged_by(2_250, 600, "99.97", "99.98"),
    ];
    let mut session = same_kernel::SameKernelSession::new_with_budgets(&cfg, None, 0).unwrap();
    for frame in &frames[..3] {
        session.step_frame_with_gate(frame, None).unwrap();
    }
    {
        let mut budget = session
            .budget_for_leg(SequentialLeg::Entropy)
            .unwrap()
            .borrow_mut();
        let cancels = budget.cancel_budget.as_mut().unwrap();
        assert_eq!(cancels.used_weight(1_600), 1);
        assert_eq!(cancels.used_weight(1_699), 1);
        assert_eq!(cancels.used_weight(1_700), 0);
    }
    session.step_frame_with_gate(&frames[3], None).unwrap();
    let (rep, _) = session.finalize_with_portfolio_stats().unwrap();
    let p = passive(&rep);
    assert_eq!(
        (p.cancels_requested_before_admission, p.expired_unfilled),
        (1, 1)
    );
    assert_eq!((p.filled_resting, p.filled_in_cancel_window), (0, 0));
    assert_eq!(rep.terminal_inv_primary, 0.0);
    assert_eq!(rep.terminal_drain_verified, Some(true));
}

#[test]
fn passive_pre_admission_cancels_for_drain_edge_or_unavailable_hedge() {
    for (drain, stale_hedge) in [(true, false), (false, false), (false, true)] {
        let mut cfg = lagged_cfg(500, 20, 0);
        if drain {
            cfg.window.eval_end_ms = 1_049;
        } else {
            cfg.core.max_hedge_book_age_ms = 20;
            cfg.track02_extensions
                .as_mut()
                .unwrap()
                .leg1_passive_cancel_edge_floor_bps = Some(0.0);
        }
        let mut trigger = lagged(1_050, "99.99", "100.00");
        trigger.hedge = if stale_hedge {
            book(1_000, "100.20", "100.21", "50")
        } else {
            book(1_050, "100.00", "100.01", "50")
        };
        let rep = run_same_kernel_basis_replay(
            &cfg,
            &[
                lagged(1_000, "99.99", "100.00"),
                trigger,
                lagged(1_120, "99.99", "100.00"),
                lagged(1_191, "99.97", "99.98"),
            ],
        )
        .unwrap();
        let p = passive(&rep);
        assert_eq!(p.cancels_requested_before_admission, 1, "{p:?}");
        assert_eq!(p.drain_cancels, u64::from(drain));
        assert_eq!(p.edge_floor_cancels, u64::from(!drain && !stale_hedge));
        assert_eq!(p.unavailable_hedge_cancels, u64::from(stale_hedge));
        assert_eq!(p.filled_resting + p.filled_in_cancel_window, 0);
    }
}

#[test]
fn delayed_passive_fill_before_cancel_send_is_not_cancel_in_flight() {
    let cfg = lagged_cfg(100, 100, 0);
    let rep = run_same_kernel_basis_replay(
        &cfg,
        &[
            lagged(1_000, "99.99", "100.00"),
            lagged(1_100, "99.99", "100.00"),
            lagged(1_120, "99.99", "100.00"),
            lagged(1_210, "99.97", "99.98"),
        ],
    )
    .unwrap();
    let p = passive(&rep);
    assert_eq!(p.fills_observed_after_cancel_effective, 1);
    assert_eq!((p.filled_resting, p.filled_in_cancel_window), (1, 0));
}

#[test]
fn delayed_passive_fill_books_witnessed_cash_when_both_inputs_are_visible() {
    let cfg = lagged_cfg(500, 0, 0);
    let slot = 1_300;
    let observation = 1_400;
    let witness = crate::strategy::relative_value::WitnessedSettlement {
        at_ms: slot,
        exchange_time_ms: slot,
        available_at_ms: None,
        rate: dec("0.0001"),
        long_cash_low_per_base: dec("-0.02"),
        long_cash_high_per_base: dec("-0.01"),
    };
    let settlement = LegSettledFunding {
        at_ms: slot,
        rate: witness.rate,
        oracle_price: dec("100"),
        settlement_currency: "USDC".into(),
        pricing_basis: "public_ledger".into(),
        witness: Some(witness),
    };
    for evidence_ms in [slot, observation, 1_421] {
        let mut entry = lagged(1_000, "99.99", "100.00");
        entry.funding_clock = Some(FundingClockSample {
            next_settlement_ms: 1_600,
            ..Default::default()
        });
        let mut session = same_kernel::SameKernelSession::new_with_budgets(&cfg, None, 0).unwrap();
        for mut frame in [
            entry,
            lagged(1_120, "99.99", "100.00"),
            lagged(slot, "99.99", "100.00"),
            lagged(observation, "99.97", "99.98"),
            lagged(1_421, "99.99", "100.00"),
            lagged(1_430, "99.99", "100.00"),
        ] {
            if frame.now_ms == evidence_ms || frame.now_ms == 1_430 {
                frame.leg_settlements[0].push(settlement.clone());
            }
            session.step_frame_with_gate(&frame, None).unwrap();
            if frame.now_ms < evidence_ms.max(observation) {
                assert_eq!(session.funding_tracker.realized_funding_net_usd(), 0.0);
            } else {
                assert!(session.funding_tracker.realized_funding_net_usd() < 0.0);
            }
        }
        assert!(session.funding_tracker.evidence_complete());
        let (rep, _) = session.finalize_with_portfolio_stats().unwrap();
        assert_eq!(rep.entries_filled, 1);
        let funding = rep.funding_attribution.unwrap();
        assert_eq!(funding.primary_settlement_events, 1);
        assert_eq!(funding.hedge_settlement_events, 0);
        assert_eq!(funding.unverified_settlement_slots, 0);
        assert_eq!(funding.primary_settlement_currency, "USDC");
        assert!((funding.realized_funding_net_usd + 0.02 * rep.terminal_inv_primary).abs() < 1e-12);
        assert!(
            (funding.realized_funding_net_upper_usd.unwrap() + 0.01 * rep.terminal_inv_primary)
                .abs()
                < 1e-12
        );
    }
}

#[test]
fn passive_fill_observed_after_settlement_cannot_attest_complete_funding() {
    let cfg = lagged_cfg(500, 0, 0);
    for (next_ms, expected_unverified) in [(Some(1_300), 1), (None, 1), (Some(1_500), 0)] {
        let mut entry = lagged(1_000, "99.99", "100.00");
        entry.funding_clock = next_ms.map(|next_settlement_ms| FundingClockSample {
            primary_funding_bps_per_period: 1.0,
            hedge_funding_bps_per_period: 0.0,
            next_settlement_ms,
            ..Default::default()
        });
        let frames = [
            entry,
            lagged(1_120, "99.99", "100.00"),
            lagged(1_400, "99.97", "99.98"),
            lagged(1_421, "99.99", "100.00"),
        ];
        let mut session = same_kernel::SameKernelSession::new_with_budgets(&cfg, None, 0).unwrap();
        for frame in &frames {
            session.step_frame_with_gate(frame, None).unwrap();
        }
        assert_eq!(
            session.funding_tracker.evidence_complete(),
            expected_unverified == 0
        );
        let (rep, _) = session.finalize_with_portfolio_stats().unwrap();
        assert_eq!(rep.entries_filled, 1);
        assert_eq!(
            rep.funding_attribution
                .map_or(0, |funding| funding.unverified_settlement_slots),
            expected_unverified
        );
    }
}

#[test]
fn passive_stale_arrival_times_out_without_accepting_an_old_quote() {
    let mut cfg = lagged_cfg(500, 100, 50);
    cfg.core.max_primary_book_age_ms = 150;
    let mut quiet = lagged(1_201, "99.97", "99.98");
    quiet.primary.source_ms = 930;
    let rep = run_same_kernel_basis_replay(
        &cfg,
        &[
            lagged(1_000, "99.99", "100.00"),
            lagged(1_050, "99.99", "100.00"),
            quiet,
        ],
    )
    .unwrap();
    let p = passive(&rep);
    assert_eq!(p.rejected_stale_book, 1);
    assert_eq!(p.filled_resting + p.filled_in_cancel_window, 0);
    assert_eq!(p.expired_unfilled, 0);
}

#[test]
fn passive_admission_uses_exact_arrival_and_ignores_older_out_of_order_book() {
    let cfg = lagged_cfg(500, 0, 50);
    let mut older_quote = lagged(1_170, "99.99", "100.00");
    older_quote.primary.source_ms = 1_035;
    let frames = [
        lagged(1_000, "99.99", "100.00"),
        lagged(1_050, "99.99", "100.00"),
        lagged(1_160, "99.98", "99.99"),
        older_quote,
        lagged(1_171, "99.97", "99.98"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let p = passive(&rep);
    assert_eq!(p.rejected_crossing, 1);
    assert_eq!(p.filled_resting + p.filled_in_cancel_window, 0);

    let exact = lagged(1_170, "99.98", "99.99");
    let rep =
        run_same_kernel_basis_replay(&cfg, &[frames[0].clone(), frames[1].clone(), exact]).unwrap();
    assert_eq!(passive(&rep).rejected_crossing, 1);
}
