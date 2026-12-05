use super::super::tests::{ll_touch, step_t1, t1_cfg};
use super::*;

const FLAT: (f64, f64) = (99.99, 100.01);
const ABOVE: (f64, f64) = (100.04, 100.06);
const BELOW: (f64, f64) = (99.94, 99.96);

fn quote(
    session: &mut Track01ShadowSession,
    now_ms: u64,
    reference: (f64, f64),
    target: (f64, f64),
    target_recv_ms: u64,
    target_depth: (f64, f64),
) -> LeadLagAction {
    step_t1(
        session,
        1002,
        now_ms,
        (
            ll_touch(reference.0, reference.1, now_ms),
            ll_touch(target.0, target.1, target_recv_ms),
        ),
        target_depth,
        0,
    )
    .unwrap()
    .unwrap()
}

fn start_passive_exit(
    side: LeadLagSide,
    replay_window: Option<Track01ReplayWindow>,
) -> Track01ShadowSession {
    let mut cfg = t1_cfg();
    cfg.replay_window = replay_window;
    cfg.arms[0].clip_usd = 100.0;
    cfg.arms[0].strategy.max_tgt_age_ms = 350;
    cfg.arms[0].strategy.exit_mode = LeadLagExitMode::PassiveTouchThenTaker {
        min_passive_ms: 100,
    };
    cfg.arms[0].passive_exit = Some(Track01PassiveExitConfig {
        maker_delay_ms: 100,
        cancel_delay_ms: 300,
        maker_fee_bps: 0.30,
    });
    let mut session = Track01ShadowSession::new(cfg, 0).unwrap();
    for now in (10_000..11_500).step_by(100) {
        quote(&mut session, now, FLAT, FLAT, now, (10.0, 10.0));
    }
    let leader = match side {
        LeadLagSide::Long => (100.09, 100.11),
        LeadLagSide::Short => (99.89, 99.91),
    };
    assert!(matches!(
        quote(&mut session, 11_500, leader, FLAT, 11_500, (10.0, 10.0)),
        LeadLagAction::Enter { side: actual, .. } if actual == side
    ));
    quote(&mut session, 11_700, leader, FLAT, 11_700, (10.0, 10.0));
    assert_eq!(
        quote(&mut session, 11_800, leader, FLAT, 11_800, (10.0, 10.0)),
        LeadLagAction::QuotePassiveExit { side }
    );
    assert_eq!(session.report().pending_exit_notional_usd, 100.0);
    session
}

fn passive(session: &Track01ShadowSession) -> Track01PassiveExitReport {
    session.report().arms[0].passive_exit.unwrap()
}

#[test]
fn track01_passive_rests_then_fills_at_limit_only_on_strict_through() {
    for (side, through, touch) in [
        (LeadLagSide::Long, ABOVE, (100.01, 100.03)),
        (LeadLagSide::Short, BELOW, (99.97, 99.99)),
    ] {
        let mut session = start_passive_exit(side, None);
        quote(&mut session, 11_850, through, through, 11_850, (10.0, 10.0));
        assert_eq!(passive(&session).admitted, 0);
        quote(&mut session, 11_900, FLAT, FLAT, 11_900, (10.0, 10.0));
        assert_eq!(passive(&session).admitted, 1);
        quote(&mut session, 11_950, touch, touch, 11_950, (10.0, 10.0));
        assert_eq!(session.report().trades, 0);
        quote(&mut session, 12_000, through, through, 12_000, (10.0, 10.0));
        let report = session.report();
        let maker = passive(&session);
        assert_eq!(report.trades, 1);
        assert_eq!(report.open_notional_usd, 0.0);
        assert_eq!(report.pending_exit_notional_usd, 0.0);
        assert_eq!(maker.fill_events, 1);
        assert_eq!(maker.cancel_in_flight_fill_events, 0);
        assert!((maker.maker_filled_notional_usd - 100.0).abs() < 1e-9);
        assert!((maker.maker_fees_usd - 0.003).abs() < 1e-9);
        assert!((report.realized_pnl_usd + 0.023).abs() < 1e-9);
    }
}

#[test]
fn track01_passive_marketable_arrival_rejects_without_fees_or_repricing() {
    let mut session = start_passive_exit(LeadLagSide::Long, None);
    let marketable = (100.01, 100.03);
    quote(
        &mut session,
        11_900,
        marketable,
        marketable,
        11_900,
        (10.0, 10.0),
    );
    quote(&mut session, 12_000, ABOVE, ABOVE, 12_000, (10.0, 10.0));
    let report = session.report();
    let maker = passive(&session);
    assert_eq!(maker.requests, 1);
    assert_eq!(maker.rejected_marketable, 1);
    assert_eq!(maker.admitted, 0);
    assert_eq!(maker.cancels, 0);
    assert_eq!(maker.maker_fees_usd, 0.0);
    assert_eq!(report.open_notional_usd, 100.0);
    assert_eq!(report.pending_exit_notional_usd, 0.0);
    assert_eq!(report.trades, 0);
    assert_eq!(
        quote(&mut session, 12_700, ABOVE, ABOVE, 12_700, (10.0, 10.0)),
        LeadLagAction::Exit {
            side: LeadLagSide::Long
        }
    );
    quote(&mut session, 12_900, ABOVE, ABOVE, 12_900, (10.0, 10.0));
    assert_eq!(session.report().trades, 1);
}

#[test]
fn track01_passive_expiry_cancels_even_on_stale_book_and_closes_only_residual() {
    let mut session = start_passive_exit(LeadLagSide::Long, None);
    quote(&mut session, 11_900, FLAT, FLAT, 11_900, (10.0, 10.0));
    quote(&mut session, 12_700, FLAT, FLAT, 11_900, (10.0, 10.0));
    assert_eq!(passive(&session).cancels, 1);
    quote(&mut session, 12_750, ABOVE, ABOVE, 12_750, (0.4, 10.0));
    // A reference callback retaining the same target quote cannot fill a second time.
    quote(&mut session, 12_800, ABOVE, ABOVE, 12_750, (0.4, 10.0));
    let residual_usd = 100.0 - 0.2 * 100.01;
    let partial = session.report();
    assert!((partial.open_notional_usd - residual_usd).abs() < 1e-9);
    assert_eq!(partial.pending_exit_notional_usd, partial.open_notional_usd);
    assert_eq!(partial.trades, 0);
    assert_eq!(passive(&session).fill_events, 1);
    assert_eq!(passive(&session).cancel_in_flight_fill_events, 1);
    // Even an older receipt first exposed to replay at cancel effectiveness cannot backfill.
    assert_eq!(
        quote(&mut session, 13_000, ABOVE, ABOVE, 12_760, (10.0, 10.0)),
        LeadLagAction::Exit {
            side: LeadLagSide::Long
        }
    );
    assert_eq!(
        session.report().open_notional_usd,
        partial.open_notional_usd
    );
    quote(&mut session, 13_200, ABOVE, ABOVE, 13_200, (10.0, 10.0));
    let closed = session.report();
    let taker_exit_usd = (100.0 / 100.01 - 0.2) * 100.04;
    assert_eq!(closed.open_notional_usd, 0.0);
    assert_eq!(closed.pending_exit_notional_usd, 0.0);
    assert_eq!(closed.trades, 1);
    assert!(closed.terminal_drain_verified);
    assert!((closed.traded_notional_usd - (100.0 + 20.002 + taker_exit_usd)).abs() < 1e-9);
    assert!(
        (closed.total_fees_usd - (0.02 + 20.002 * 0.30e-4 + taker_exit_usd * 2.0e-4)).abs() < 1e-9
    );
}

#[test]
fn track01_passive_drain_does_not_backdate_cancel_or_charge_a_rejected_order() {
    let drain = Track01ReplayWindow {
        decision_end_ms: 12_000,
        drain_end_ms: 13_300,
    };
    let mut session = start_passive_exit(LeadLagSide::Long, Some(drain));
    // There is no eligible target quote at order arrival or on the first drain callback.
    quote(&mut session, 12_400, FLAT, FLAT, 11_800, (10.0, 10.0));
    assert_eq!(passive(&session).cancels, 0);
    assert!(!session.report().terminal_drain_verified);
    // This delayed admission evidence is still within the cancel window. The marketable
    // request never rested, so no cancel counts and only the fallback may close.
    assert_eq!(
        quote(&mut session, 12_500, ABOVE, ABOVE, 12_500, (10.0, 10.0)),
        LeadLagAction::Exit {
            side: LeadLagSide::Long
        }
    );
    assert_eq!(passive(&session).rejected_marketable, 1);
    assert_eq!(passive(&session).cancels, 0);
    quote(&mut session, 12_700, ABOVE, ABOVE, 12_700, (10.0, 10.0));
    assert!(session.report().terminal_drain_verified);
    assert_eq!(session.report().trades, 1);
}
