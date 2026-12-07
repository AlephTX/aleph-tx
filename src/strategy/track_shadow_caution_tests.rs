use super::tests::{mk_touch, t2_cfg, warm_track02_session};
use super::{Track02MakerTradePrintInput, utc_day_from_ms};
use crate::strategy::defense_fsm::{DefenseFsmConfig, DefenseState};

#[test]
fn track02_defense_fsm_scales_caution_and_keeps_reducing_unthrottled() {
    let mut cfg = t2_cfg();
    cfg.pairs[0].clip_usd = 500.0;
    cfg.defense = Some(DefenseFsmConfig {
        caution_feed_staleness_ms: 1_000,
        reduce_only_feed_staleness_ms: 4_000,
        halt_feed_staleness_ms: 10_000,
        caution_size_scale: 0.50,
        min_dwell_ms: 5_000,
        ..DefenseFsmConfig::default()
    });
    let (mut s, mut t, _) = warm_track02_session(cfg);

    // Trigger Caution via hedge feed staleness = 1_500ms (>= 1_000 caution, < 4_000 reduce_only).
    t += 1_500;
    s.on_reference_mid(1002, t - 20, 100.0);
    s.on_reference_mid(1002, t, 100.0);
    let q_caution = s
        .on_pair_books(
            1002,
            t,
            mk_touch(99.99, 100.01, t),
            mk_touch(99.99, 100.01, t - 1_500),
            utc_day_from_ms(t),
        )
        .unwrap()
        .unwrap();
    assert_eq!(s.defense_state(), Some(DefenseState::Caution));
    let bid = q_caution.bid.expect("opening bid allowed in Caution");

    // Opening fill in Caution must scale by caution_size_scale (0.50 * $500 = $250 -> +0.50 clips).
    assert!(
        s.on_maker_trade_print(Track02MakerTradePrintInput {
            symbol_id: 1002,
            now_ms: t,
            trade_px: bid - 0.01,
            trade_sz: 10.0,
            is_buy_aggressor: false,
            hedge: mk_touch(99.99, 100.01, t),
            utc_day: utc_day_from_ms(t),
        })
        .unwrap()
    );
    let r_after_open = s.report();
    assert!((r_after_open.pairs[0].inventory_clips - 0.50).abs() < 1e-9);
    assert!((r_after_open.pairs[0].maker_qty * bid - 250.0).abs() < 1e-6);

    // Now long (+0.50 clips): reducing ask must stay UNTHROTTLED (1.0 * $500) even in Caution!
    t += 100;
    s.on_reference_mid(1002, t, 100.0);
    let q_next = s
        .on_pair_books(
            1002,
            t,
            mk_touch(99.99, 100.01, t),
            mk_touch(99.99, 100.01, t),
            utc_day_from_ms(t),
        )
        .unwrap()
        .unwrap();
    let ask = q_next.ask.expect("reducing ask allowed");
    assert!(
        s.on_maker_trade_print(Track02MakerTradePrintInput {
            symbol_id: 1002,
            now_ms: t,
            trade_px: ask + 0.01,
            trade_sz: 10.0,
            is_buy_aggressor: true,
            hedge: mk_touch(99.99, 100.01, t),
            utc_day: utc_day_from_ms(t),
        })
        .unwrap()
    );
    let r_after_reduce = s.report();
    // Full 1.0 clip ($500) executed on the reducing ask (+0.50 - 1.00 = -0.50 clips).
    assert!((r_after_reduce.pairs[0].inventory_clips - (-0.50)).abs() < 1e-9);
}

#[test]
fn track02_defense_fsm_blocks_opening_quotes_and_preserves_reducing_leg() {
    let mut cfg = t2_cfg();
    cfg.defense = Some(DefenseFsmConfig {
        reduce_only_feed_staleness_ms: 3_000,
        halt_feed_staleness_ms: 10_000,
        min_dwell_ms: 5_000,
        ..DefenseFsmConfig::default()
    });
    let (mut s, mut t, q) = warm_track02_session(cfg);
    let bid = q.bid.expect("bid should quote");

    // Fill maker bid to carry +1.0 clip long inventory (ask is reduce-only, bid is opening).
    assert!(
        s.on_maker_trade_print(Track02MakerTradePrintInput {
            symbol_id: 1002,
            now_ms: t,
            trade_px: bid - 0.01,
            trade_sz: 10.0,
            is_buy_aggressor: false,
            hedge: mk_touch(99.99, 100.01, t),
            utc_day: utc_day_from_ms(t),
        })
        .unwrap()
    );
    assert!(s.report().pairs[0].inventory_clips > 0.0);

    // Stale hedge book (now_ms - hedge.recv_ms = 3_500 >= 3_000 reduce_only threshold, < 5_000 max_book_age_ms):
    // DefenseFsm escalates to ReduceOnly -> opening bid MUST be blocked while reducing ask MUST remain!
    t += 3_500;
    s.on_reference_mid(1002, t - 20, 100.0);
    s.on_reference_mid(1002, t, 100.0);
    let q_def = s
        .on_pair_books(
            1002,
            t,
            mk_touch(99.99, 100.01, t),
            mk_touch(99.99, 100.01, t - 3_500),
            utc_day_from_ms(t),
        )
        .unwrap()
        .unwrap();
    assert_eq!(s.defense_state(), Some(DefenseState::ReduceOnly));
    assert_eq!(q_def.bid, None, "opening bid must be blocked in ReduceOnly");
    assert!(
        q_def.ask.is_some(),
        "reducing ask must stay active in ReduceOnly"
    );
    let rep = s.report();
    assert!(rep.defense_state_transitions >= 1);
    assert!(rep.defense_blocked_entries >= 1);
}
