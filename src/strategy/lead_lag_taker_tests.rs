use super::tests::{cfg, l1, warm_l1};
use super::*;

#[test]
fn stale_and_clock_regression_fail_closed_with_l1_books() {
    let mut e = LeadLagTaker::new(LeadLagTakerConfig {
        use_microprice_fair: true,
        ..cfg()
    })
    .unwrap();
    let t = warm_l1(&mut e, 10_000, 20);
    let prev_dev = e.last_dev_bps();

    // Crossed book, negative size, future timestamp, and clock regression all fail closed.
    let mk_obs = |bid_px, bid_sz, ask_px| L1BookObs {
        bid_px,
        bid_sz,
        ask_px,
        ask_sz: 5.0,
        recv_ms: t,
    };
    for bad_ref in [
        mk_obs(100.1, 5.0, 100.0),
        mk_obs(100.0, -1.0, 100.1),
        l1(100.0, 0.005, 5.0, 5.0, t + 1),
    ] {
        assert_eq!(
            e.observe_l1_books(t, bad_ref, None, l1(100.0, 0.005, 5.0, 5.0, t)),
            LeadLagAction::Blocked(LeadLagBlock::InvalidInput)
        );
    }
    // Clock regression (`now_ms < last_obs_ms`)
    assert_eq!(
        e.observe_l1_books(
            t - 200,
            l1(105.0, 0.005, 5.0, 5.0, t - 200),
            None,
            l1(100.0, 0.005, 5.0, 5.0, t - 200),
        ),
        LeadLagAction::Blocked(LeadLagBlock::InvalidInput)
    );
    assert_eq!(e.last_dev_bps(), prev_dev);

    // Stale confirm book fails closed when `require_dual_leader_confirm` is enabled.
    let mut e2 = LeadLagTaker::new(LeadLagTakerConfig {
        require_dual_leader_confirm: true,
        use_microprice_fair: true,
        ..cfg()
    })
    .unwrap();
    let t2 = warm_l1(&mut e2, 10_000, 20);
    assert_eq!(
        e2.observe_l1_books(
            t2,
            l1(100.10, 0.005, 5.0, 5.0, t2),
            Some(l1(100.10, 0.005, 5.0, 5.0, t2 - 6_000)),
            l1(100.0, 0.005, 5.0, 5.0, t2),
        ),
        LeadLagAction::Idle
    );
    assert_eq!(e2.position(), None);
}

#[test]
fn exit_retains_position_without_terminal_evidence_and_clear_unfilled_refuses_post_exit() {
    let mut e = LeadLagTaker::new(LeadLagTakerConfig {
        ref_reversal_exit_bps: Some(3.0),
        ..cfg()
    })
    .unwrap();
    let t = warm_l1(&mut e, 10_000, 20);
    assert!(matches!(
        e.observe(t, 100.06, t, 100.0, t),
        LeadLagAction::Enter {
            side: LeadLagSide::Long,
            ..
        }
    ));
    assert!(!e.is_exit_pending());

    // Before exit triggers, clear_unfilled_entry() succeeds cleanly (e.g. skipped entry).
    assert!(e.clear_unfilled_entry());
    assert_eq!(e.position(), None);

    // Re-enter and trigger timeout Exit -> exit_triggered becomes true.
    let t2 = warm_l1(&mut e, t + 500, 20);
    assert!(matches!(
        e.observe(t2, 100.06, t2, 100.0, t2),
        LeadLagAction::Enter {
            side: LeadLagSide::Long,
            ..
        }
    ));
    let ex = e.observe(t2 + 1_300, 100.06, t2 + 1_300, 100.0, t2 + 1_300);
    assert_eq!(
        ex,
        LeadLagAction::Exit {
            side: LeadLagSide::Long
        }
    );
    assert!(e.is_exit_pending());
    assert_eq!(e.position(), Some(LeadLagSide::Long));

    // Subsequent stale-target ticks or clear_unfilled_entry() MUST NOT drop open exposure
    // without authoritative notify_exit_filled().
    assert_eq!(
        e.observe(t2 + 1_400, 100.06, t2 + 1_400, 100.0, t2 - 6_000),
        LeadLagAction::Blocked(LeadLagBlock::StaleTarget)
    );
    assert!(!e.clear_unfilled_entry());
    assert_eq!(e.position(), Some(LeadLagSide::Long));

    e.notify_exit_filled();
    assert!(!e.is_exit_pending());
    assert_eq!(e.position(), None);
}

#[test]
fn update_entry_tgt_mid_refreshes_catchup_anchor_and_ignores_invalid() {
    let mut e = LeadLagTaker::new(LeadLagTakerConfig {
        exit_on_catchup_frac: Some(0.5),
        hold_ms: 5_000,
        ..cfg()
    })
    .unwrap();
    let t = warm_l1(&mut e, 10_000, 20);
    assert!(matches!(
        e.observe(t, 100.06, t, 100.0, t),
        LeadLagAction::Enter {
            side: LeadLagSide::Long,
            ..
        }
    ));
    // Re-anchor entry_tgt_mid to delayed arrival fill mid (100.03), then ignore invalid values.
    e.update_entry_tgt_mid(100.03);
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        e.update_entry_tgt_mid(bad);
    }

    // At 100.035 (+0.5 bps over new anchor, +3.5 bps over original 100.0), catchup must NOT trigger.
    assert_eq!(
        e.observe(t + 400, 100.06, t + 400, 100.035, t + 400),
        LeadLagAction::Idle
    );
    // Once target moves +4 bps above re-anchored 100.03 (>= 0.5 * 6 bps), catchup triggers Exit.
    assert_eq!(
        e.observe(t + 500, 100.06, t + 500, 100.07, t + 500),
        LeadLagAction::Exit {
            side: LeadLagSide::Long
        }
    );
}
