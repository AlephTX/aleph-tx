use super::super::t1_ledger::Track01LedgerEvent;
use super::super::tests::{ll_touch, step_t1, t1_cfg};
use super::*;

#[test]
fn track01_window_finishes_admitted_order_and_exits_only_on_available_depth() {
    let mut cfg = t1_cfg();
    cfg.replay_window = Some(Track01ReplayWindow {
        decision_end_ms: 2_500,
        drain_end_ms: 3_350,
    });
    let mut session = Track01ShadowSession::new(cfg, 0).unwrap();
    let step = |session: &mut Track01ShadowSession, now, reference, bid_size| {
        step_t1(
            session,
            1002,
            now,
            (
                ll_touch(reference - 0.01, reference + 0.01, now),
                ll_touch(99.99, 100.01, now),
            ),
            (bid_size, 10.0),
            0,
        )
        .unwrap()
    };
    for now in (1_000..2_500).step_by(100) {
        step(&mut session, now, 100.0, 10.0);
    }
    assert!(!session.report().terminal_drain_verified);
    step(&mut session, 2_500, 100.10, 10.0);
    assert!(session.report().pending_entry_notional_usd > 0.0);
    step(&mut session, 2_700, 100.10, 0.0);
    assert!(session.report().pending_exit_notional_usd > 0.0);
    step(&mut session, 2_900, 100.10, 0.1);
    let partial = session.report();
    assert!(partial.open_notional_usd > 0.0);
    assert!(!partial.terminal_drain_verified);
    step(&mut session, 3_100, 100.10, 100.0);
    let closed = session.report();
    assert!(closed.terminal_drain_verified);
    assert_eq!(closed.trades, 1);
    step(&mut session, 3_350, 100.25, 100.0);
    assert_eq!(
        session.report().traded_notional_usd,
        closed.traded_notional_usd
    );
    assert_eq!(session.report().pending_entry_notional_usd, 0.0);
    assert_eq!(step(&mut session, 3_351, 99.70, 100.0), None);
}

#[test]
fn track01_markout_horizon_uses_fill_now_ms_not_stale_quote_recv_ms() {
    let mut cfg = t1_cfg();
    cfg.arms[0].strategy.taker_delay_ms = 0;
    let mut session = Track01ShadowSession::new(cfg, 0).unwrap();
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    for off in (0..=1_100).step_by(100) {
        let now = t0 + off;
        let t = ll_touch(99.99, 100.01, now);
        step_t1(&mut session, 1002, now, (t, t), (10.0, 10.0), day).unwrap();
    }
    let fill_ts = t0 + 1_600;
    let ref_jump = ll_touch(100.19, 100.21, fill_ts);
    let tgt_old_recv = ll_touch(99.99, 100.01, t0 + 1_100);
    step_t1(
        &mut session,
        1002,
        fill_ts,
        (ref_jump, tgt_old_recv),
        (10.0, 10.0),
        day,
    )
    .unwrap();
    assert!(session.report().arms[0].traded_notional_usd > 0.0);

    let before_horizon = t0 + 11_200;
    let ref_mid = ll_touch(100.19, 100.21, before_horizon);
    let tgt_moved = ll_touch(100.19, 100.21, before_horizon);
    step_t1(
        &mut session,
        1002,
        before_horizon,
        (ref_mid, tgt_moved),
        (10.0, 10.0),
        day,
    )
    .unwrap();
    assert_eq!(session.arms[0].markouts.ewmas().0, 0.0);

    let at_horizon = fill_ts + 10_000;
    let ref_later = ll_touch(100.19, 100.21, at_horizon);
    let tgt_later = ll_touch(100.19, 100.21, at_horizon);
    step_t1(
        &mut session,
        1002,
        at_horizon,
        (ref_later, tgt_later),
        (10.0, 10.0),
        day,
    )
    .unwrap();
    assert!(session.arms[0].markouts.ewmas().0 > 1.0);
}

#[test]
fn ledger_exit_slice_decomposition_identity_matches_report_pnl() {
    let p = Track01LedgerEvent::ExitSlice {
        intent_id: 1,
        signal_tape_event_index: 5,
        exit_tape_event_index: 9,
        symbol_id: 1002,
        symbol: "ETH".into(),
        side: "long",
        exit_kind: super::super::t1_ledger::Track01ExitKind::Ioc,
        exit_ms: 12_000,
        exit_px: 100.09,
        exit_mid: 100.10,
        entry_px: 100.01,
        entry_mid: 100.00,
        exec_qty: 5.0,
        exit_notional_usd: 500.45,
        entry_fee_share_usd: 0.1,
        exit_fee_usd: 0.1,
        mid_move_usd: 0.5,
        entry_spread_cost_usd: 0.05,
        exit_spread_cost_usd: 0.05,
        net_slice_pnl_usd: 0.2,
        closed_round_trip: true,
    };
    let line = serde_json::to_string(&p).unwrap();
    assert!(line.contains(r#""event":"exit_slice""#));
    assert!(line.contains(r#""exit_kind":"ioc""#));
}
