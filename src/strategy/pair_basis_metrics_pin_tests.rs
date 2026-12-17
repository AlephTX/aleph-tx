//! Pin-dominance, receipt-floor retention, and unverified healing unit tests for
//! [`super::super::BookOrderState`].

use super::*;

#[test]
fn future_source_invalid_book_hedge_fill_with_earlier_receipt_heals_on_repoll() {
    let cfg = test_core_cfg(); // max_venue_clock_skew_ms = 250
    let obs = |bo: &mut BookOrderState, now: u64, bk: &NormalizedLegBook| {
        record_trusted_hedge_quote(&cfg, now, bk, &mut bo.hedge_quote, &mut bo.last_mid)
    };
    for fill_rx in [10_450_u64, 10_380] {
        let mut bo = BookOrderState::default();
        assert_eq!(
            obs(&mut bo, 10_400, &mk_book(10_300, 10_400, 10000, 10002)),
            LegQuoteOrder::Fresh {
                effective_receipt_ms: 10_400
            }
        );

        let b = mk_book(10_800, fill_rx, 11000, 11002);
        let ord = obs(&mut bo, 10_500, &b);
        assert_eq!(ord, LegQuoteOrder::InvalidBook);
        let (mut p_rx, mut h_rx) = (10_400, 10_400);
        bo.record_traded_book(LegRole::Hedge, &b, ord, 10_500, &mut p_rx, &mut h_rx);
        bo.constrain_hedge_valuation_from_fill(
            &cfg,
            LegRole::Hedge,
            &b,
            ord,
            10_500,
            10_500,
            Some(Decimal::new(11002, 2)),
        );
        assert!(bo.last_mid.valid_window(&cfg).is_none());
        assert!((bo.last_mid.mid_px - 110.02).abs() < 1e-9);

        // Pre-fill duplicate A (source=10_300, eff_rx=10_400) MUST NOT clear unverified gate.
        assert_eq!(
            obs(&mut bo, 10_550, &mk_book(10_300, 10_550, 10000, 10002)),
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms: 10_400
            }
        );
        assert!(bo.last_mid.valid_window(&cfg).is_none());

        // At now=10_600 (10_600 + 250 >= 10_800), clean re-poll promotes pinned source & caps window.
        let mut b_repoll = b.clone();
        b_repoll.receipt_ms = 10_600;
        assert_eq!(
            obs(&mut bo, 10_600, &b_repoll),
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms: fill_rx
            }
        );
        let want_win = Some((10_550, fill_rx + cfg.max_hedge_book_age_ms));
        assert_eq!(bo.last_mid.valid_window(&cfg), want_win);
        if fill_rx >= 10_400 {
            assert_eq!(
                (bo.last_mid.source_ms, bo.last_mid.receipt_ms),
                (10_800, fill_rx)
            );
            assert!((bo.last_mid.mid_px - 110.01).abs() < 1e-9);
        } else {
            assert_eq!(
                (bo.last_mid.source_ms, bo.last_mid.receipt_ms),
                (10_300, 10_400)
            );
            assert!((bo.last_mid.mid_px - 110.02).abs() < 1e-9);
            let mut b2 = b.clone();
            b2.receipt_ms = 10_650;
            assert_eq!(
                obs(&mut bo, 10_650, &b2),
                LegQuoteOrder::SameSourceDuplicate {
                    effective_receipt_ms: fill_rx
                }
            );
            assert!((bo.last_mid.mid_px - 110.02).abs() < 1e-9);
            assert_eq!(bo.last_mid.valid_window(&cfg), want_win);
        }
    }
}

#[test]
fn multi_pin_dominance_and_surpassed_receipt_floor_prevent_valuation_downgrade() {
    let cfg = test_core_cfg(); // max_venue_clock_skew_ms = 250
    let obs = |bo: &mut BookOrderState, now: u64, bk: &NormalizedLegBook| {
        record_trusted_hedge_quote(&cfg, now, bk, &mut bo.hedge_quote, &mut bo.last_mid)
    };
    let (inv, reg) = (LegQuoteOrder::InvalidBook, LegQuoteOrder::TimeRegressed);

    // 1. Consecutive unverified fills with older source OR earlier receipt drop pin heal (Carbon R8).
    for (s2, rx2) in [(10_800, 10_450), (10_950, 10_420)] {
        let (mut bo, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
        obs(&mut bo, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
        for (src, rx, px, ts) in [(10_900, 10_450, 12002, 10_500), (s2, rx2, 10002, 10_550)] {
            let bk = mk_book(src, rx, px - 2, px);
            bo.record_traded_book(LegRole::Hedge, &bk, inv, ts, &mut p_rx, &mut h_rx);
            bo.constrain_hedge_valuation_from_fill(
                &cfg,
                LegRole::Hedge,
                &bk,
                inv,
                ts,
                ts,
                Some(Decimal::new(px, 2)),
            );
        }
        assert_eq!(bo.last_mid.unverified_pinned_source, None);
        obs(&mut bo, 10_750, &mk_book(s2, 10_750, 10000, 10002));
        assert!(bo.last_mid.valid_window(&cfg).is_none());
        assert!((bo.last_mid.mid_px - 120.02).abs() < 1e-9);
    }

    // 2. Resident higher-source TimeRegressed pin blocks lower-source instant-fill re-poll (Carbon R8).
    let (mut bo, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut bo, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
    bo.record_traded_book(
        LegRole::Hedge,
        &mk_book(10_900, 10_380, 12000, 12002),
        reg,
        10_450,
        &mut p_rx,
        &mut h_rx,
    );
    let mid_bad = mk_book(10_800, 19_900, 10000, 10002);
    bo.record_traded_book(LegRole::Hedge, &mid_bad, inv, 10_500, &mut p_rx, &mut h_rx);
    bo.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &mid_bad,
        inv,
        10_500,
        10_500,
        Some(Decimal::new(10002, 2)),
    );
    assert_eq!(bo.last_mid.unverified_pinned_source, None);
    obs(&mut bo, 10_600, &mk_book(10_800, 10_600, 10000, 10002));
    assert!(bo.last_mid.valid_window(&cfg).is_none());
    assert!((bo.last_mid.mid_px - 120.01).abs() < 1e-9);

    // 3. Carbon R9 #1: bk1 (10_900/10_420) InvalidBook + dup A (10_550) + bk2 (10_800/10_460, 120.01) TimeRegressed.
    let (mut c1, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut c1, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
    let bk1 = mk_book(10_900, 10_420, 10000, 10002);
    c1.record_traded_book(LegRole::Hedge, &bk1, inv, 10_510, &mut p_rx, &mut h_rx);
    c1.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &bk1,
        inv,
        10_510,
        10_510,
        Some(Decimal::new(10002, 2)),
    );
    obs(&mut c1, 10_550, &mk_book(10_300, 10_550, 10000, 10002));
    c1.record_traded_book(
        LegRole::Hedge,
        &mk_book(10_800, 10_460, 12000, 12002),
        reg,
        10_600,
        &mut p_rx,
        &mut h_rx,
    );
    assert_eq!(c1.last_mid.unverified_pinned_source, None);
    obs(&mut c1, 10_700, &mk_book(10_900, 10_700, 10000, 10002));
    assert!(c1.last_mid.valid_window(&cfg).is_none());
    assert!((c1.last_mid.mid_px - 120.01).abs() < 1e-9);

    // 4. Carbon R9 #2: bk1 (10_800/10_450, 100.72) InvalidBook + bk2 (10_850/10_420, 100.01) TimeRegressed -> repoll bk1 then bk2.
    let (mut c2, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut c2, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
    obs(&mut c2, 10_480, &mk_book(10_300, 10_480, 10000, 10002));
    let b1 = mk_book(10_800, 10_450, 10070, 10072);
    c2.record_traded_book(LegRole::Hedge, &b1, inv, 10_500, &mut p_rx, &mut h_rx);
    c2.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &b1,
        inv,
        10_500,
        10_500,
        Some(Decimal::new(10072, 2)),
    );
    c2.record_traded_book(
        LegRole::Hedge,
        &mk_book(10_850, 10_420, 10000, 10002),
        reg,
        10_610,
        &mut p_rx,
        &mut h_rx,
    );
    assert_eq!(c2.last_mid.unverified_pinned_source, None);
    obs(&mut c2, 10_750, &mk_book(10_800, 10_750, 10070, 10072));
    obs(&mut c2, 10_850, &mk_book(10_850, 10_850, 10000, 10002));
    assert!(c2.last_mid.valid_window(&cfg).is_none());
    assert!((c2.last_mid.mid_px - 100.72).abs() < 1e-9);

    // 5. Sequential promotion of two TimeRegressed pins (unverified==0) retains bk1's receipt floor.
    let (mut c3, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut c3, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
    obs(&mut c3, 10_480, &mk_book(10_300, 10_480, 10000, 10002));
    c3.record_traded_book(
        LegRole::Hedge,
        &mk_book(10_800, 10_450, 12000, 12002),
        reg,
        10_500,
        &mut p_rx,
        &mut h_rx,
    );
    c3.record_traded_book(
        LegRole::Hedge,
        &mk_book(10_850, 10_420, 10000, 10002),
        reg,
        10_520,
        &mut p_rx,
        &mut h_rx,
    );
    obs(&mut c3, 10_750, &mk_book(10_800, 10_750, 12000, 12002));
    obs(&mut c3, 10_850, &mk_book(10_850, 10_850, 10000, 10002));
    assert!((c3.last_mid.mid_px - 120.01).abs() < 1e-9);

    // 6. Unhealed pre-fill Fresh frame AND SameSourceConflict with later receipt invalidate pin heal.
    for conflict in [false, true] {
        let (mut c4, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
        obs(&mut c4, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
        c4.record_traded_book(LegRole::Hedge, &bk1, inv, 10_510, &mut p_rx, &mut h_rx);
        c4.constrain_hedge_valuation_from_fill(
            &cfg,
            LegRole::Hedge,
            &bk1,
            inv,
            10_510,
            10_510,
            Some(Decimal::new(10002, 2)),
        );
        if conflict {
            obs(&mut c4, 10_600, &mk_book(10_300, 10_600, 12000, 12002));
        } else {
            obs(&mut c4, 10_600, &mk_book(10_500, 10_460, 12000, 12002));
        }
        assert_eq!(c4.last_mid.unverified_pinned_source, None);
        obs(&mut c4, 10_700, &mk_book(10_900, 10_700, 10000, 10002));
        assert!(c4.last_mid.valid_window(&cfg).is_none());
        assert!((c4.last_mid.mid_px - 120.01).abs() < 1e-9);
    }

    // 7. Same-source double-pin with identical content (`valid_rx=10_450, max_rx=10_460`) still heals cleanly.
    let (mut c5, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut c5, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
    for rx in [10_450_u64, 10_460] {
        let bk = mk_book(10_800, rx, 11000, 11002);
        c5.record_traded_book(LegRole::Hedge, &bk, inv, 10_500, &mut p_rx, &mut h_rx);
        c5.constrain_hedge_valuation_from_fill(
            &cfg,
            LegRole::Hedge,
            &bk,
            inv,
            10_500,
            10_500,
            Some(Decimal::new(11002, 2)),
        );
    }
    assert_eq!(c5.last_mid.unverified_pinned_source, Some((10_800, 10_450)));
    obs(&mut c5, 10_600, &mk_book(10_800, 10_600, 11000, 11002));
    assert!(c5.last_mid.valid_window(&cfg).is_some());
    assert!((c5.last_mid.mid_px - 110.01).abs() < 1e-9);
}

#[test]
fn carbon_p1_time_regressed_fills_fresh_receipt_floors_overflow_startup_and_advancing_pins() {
    let cfg = test_core_cfg(); // max_venue_clock_skew_ms = 250
    let obs = |bo: &mut BookOrderState, now: u64, bk: &NormalizedLegBook| {
        record_trusted_hedge_quote(&cfg, now, bk, &mut bo.hedge_quote, &mut bo.last_mid)
    };
    let (inv, reg, conf) = (
        LegQuoteOrder::InvalidBook,
        LegQuoteOrder::TimeRegressed,
        LegQuoteOrder::SameSourceConflict,
    );

    // P1-1 Trace A1: Source-regressed TimeRegressed Hedge fill floors mid_px & fences valuation.
    let (mut a1, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut a1, 10_400, &mk_book(10_500, 10_400, 10000, 10002));
    let bk_reg = mk_book(10_480, 10_520, 10070, 10072);
    assert_eq!(obs(&mut a1, 10_520, &bk_reg), reg);
    a1.record_traded_book(LegRole::Hedge, &bk_reg, reg, 10_520, &mut p_rx, &mut h_rx);
    a1.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &bk_reg,
        reg,
        10_520,
        10_750,
        Some(Decimal::new(10072, 2)),
    );
    assert!((a1.last_mid.mid_px - 100.72).abs() < 1e-9);
    assert!(a1.last_mid.valid_window(&cfg).is_none());

    // P1-1 Trace A2: Partial InvalidBook fill bk1 followed by source-regressed TimeRegressed fill
    // bk_reg ($150.02) MUST block bk1 re-poll from downgrading valuation to 100.71.
    let (mut a2, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut a2, 10_400, &mk_book(10_500, 10_400, 10000, 10002));
    let bk1 = mk_book(10_900, 10_450, 10070, 10072);
    a2.record_traded_book(LegRole::Hedge, &bk1, inv, 10_525, &mut p_rx, &mut h_rx);
    a2.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &bk1,
        inv,
        10_525,
        10_525,
        Some(Decimal::new(10072, 2)),
    );
    let bk_reg2 = mk_book(10_480, 10_530, 15000, 15002);
    a2.record_traded_book(LegRole::Hedge, &bk_reg2, reg, 10_760, &mut p_rx, &mut h_rx);
    a2.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &bk_reg2,
        reg,
        10_760,
        10_760,
        Some(Decimal::new(15002, 2)),
    );
    assert_eq!(a2.last_mid.unverified_pinned_source, None);
    obs(&mut a2, 10_700, &mk_book(10_900, 10_700, 10070, 10072));
    assert!(a2.last_mid.valid_window(&cfg).is_none());
    assert!((a2.last_mid.mid_px - 150.02).abs() < 1e-9);

    // P1-1 Trace B + SameSourceConflict fill: pre-fill cached Fresh quote cannot downgrade fill_px.
    for ord in [reg, conf] {
        let (mut b, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
        obs(&mut b, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
        obs(&mut b, 10_480, &mk_book(10_300, 10_480, 10000, 10002));
        let traded = if ord == reg {
            mk_book(10_450, 10_460, 10070, 10072)
        } else {
            let c = mk_book(10_300, 10_500, 10070, 10072);
            assert_eq!(obs(&mut b, 10_500, &c), conf);
            c
        };
        b.record_traded_book(LegRole::Hedge, &traded, ord, 10_500, &mut p_rx, &mut h_rx);
        b.constrain_hedge_valuation_from_fill(
            &cfg,
            LegRole::Hedge,
            &traded,
            ord,
            10_500,
            10_750,
            Some(Decimal::new(12000, 2)),
        );
        obs(&mut b, 10_850, &mk_book(10_460, 10_680, 10000, 10002));
        assert!(b.last_mid.valid_window(&cfg).is_none());
        assert!((b.last_mid.mid_px - 120.00).abs() < 1e-9);
    }

    // P1-2a: Fresh quote older than resident OR pruned pin receipt_ms cannot downgrade last_mid.
    for q_src in [10_500_u64, 10_950] {
        let (mut f, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
        obs(&mut f, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
        let p = mk_book(10_900, 10_550, 15000, 15002);
        f.record_traded_book(LegRole::Hedge, &p, inv, 10_550, &mut p_rx, &mut h_rx);
        assert!((f.last_mid.mid_px - 150.01).abs() < 1e-9);
        assert!(matches!(
            obs(&mut f, 10_700, &mk_book(q_src, 10_420, 10000, 10002)),
            LegQuoteOrder::Fresh {
                effective_receipt_ms: 10_420
            }
        ));
        assert!((f.last_mid.mid_px - 150.01).abs() < 1e-9);
        assert_eq!(f.last_mid.receipt_ms, 10_400);
        // Genuine post-pin Fresh quote (rx=10_750 >= 10_550) still updates cleanly (liveness!).
        obs(&mut f, 10_750, &mk_book(q_src + 50, 10_750, 10000, 10002));
        assert!((f.last_mid.mid_px - 100.01).abs() < 1e-9);
    }

    // P1-2b: 65th overflowing pin preserves surpassed_max_receipt_ms after overflow clears.
    let (mut ov, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut ov, 10_000, &mk_book(10_000, 10_000, 10000, 10002));
    obs(&mut ov, 10_600, &mk_book(10_000, 10_600, 10000, 10002));
    for i in 1..=(MAX_TRADED_SOURCE_PINS as u64 - 1) {
        ov.record_traded_book(
            LegRole::Hedge,
            &mk_book(11_000 + i, 10_100, 10000, 10002),
            reg,
            10_600,
            &mut p_rx,
            &mut h_rx,
        );
    }
    ov.record_traded_book(
        LegRole::Hedge,
        &mk_book(12_000, 10_200, 10000, 10002),
        reg,
        10_600,
        &mut p_rx,
        &mut h_rx,
    );
    ov.record_traded_book(
        LegRole::Hedge,
        &mk_book(11_500, 10_500, 15000, 15002),
        reg,
        10_600,
        &mut p_rx,
        &mut h_rx,
    );
    assert!(ov.hedge_quote.has_pin_overflow());
    assert!((ov.last_mid.mid_px - 150.01).abs() < 1e-9);
    obs(&mut ov, 11_800, &mk_book(12_000, 11_800, 10000, 10002));
    assert!(!ov.hedge_quote.has_pin_overflow());
    assert!((ov.last_mid.mid_px - 150.01).abs() < 1e-9);

    // P1-2c: Startup SameSourceDuplicate (last_mid.source_ms == 0) obeys traded_pins & freshness.
    let (mut st, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    st.record_traded_book(
        LegRole::Hedge,
        &mk_book(10_800, 10_250, 10000, 10002),
        inv,
        10_300,
        &mut p_rx,
        &mut h_rx,
    );
    st.record_traded_book(
        LegRole::Hedge,
        &mk_book(10_900, 10_340, 15000, 15002),
        inv,
        10_350,
        &mut p_rx,
        &mut h_rx,
    );
    obs(&mut st, 10_600, &mk_book(10_800, 10_600, 10000, 10002));
    assert!((st.last_mid.mid_px - 150.01).abs() < 1e-9);
    assert_eq!(st.last_mid.source_ms, 0);

    // P1-3: Consecutive advancing unverified fills promote unverified_pinned_source and heal cleanly,
    // while a missed advancing unwind blocks both pins from healing.
    let (mut adv, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut adv, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
    let f1 = mk_book(10_800, 10_450, 10070, 10072);
    adv.record_traded_book(LegRole::Hedge, &f1, inv, 10_500, &mut p_rx, &mut h_rx);
    adv.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &f1,
        inv,
        10_500,
        10_510,
        Some(Decimal::new(10072, 2)),
    );
    let mut missed = adv.clone();
    let f2 = mk_book(10_850, 10_520, 11000, 11002);
    // Filled branch: promotes unverified_pinned_source to (10_850, 10_520) and heals on re-poll.
    adv.record_traded_book(LegRole::Hedge, &f2, inv, 10_530, &mut p_rx, &mut h_rx);
    adv.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &f2,
        inv,
        10_530,
        10_550,
        Some(Decimal::new(11002, 2)),
    );
    assert_eq!(
        adv.last_mid.unverified_pinned_source,
        Some((10_850, 10_520))
    );
    obs(&mut adv, 10_650, &mk_book(10_850, 10_650, 11000, 11002));
    assert!(adv.last_mid.valid_window(&cfg).is_some());
    assert!((adv.last_mid.mid_px - 110.01).abs() < 1e-9);
    // Missed unwind branch: neither 10_800 nor 10_850 heals, and promoting 10_850 clears pin.
    missed.record_traded_book(LegRole::Hedge, &f2, inv, 10_530, &mut p_rx, &mut h_rx);
    obs(&mut missed, 10_650, &mk_book(10_800, 10_650, 10070, 10072));
    assert!(missed.last_mid.valid_window(&cfg).is_none());
    obs(&mut missed, 10_660, &mk_book(10_850, 10_660, 11000, 11002));
    assert!(missed.last_mid.valid_window(&cfg).is_none());
    assert_eq!(missed.last_mid.unverified_pinned_source, None);
}

#[test]
fn carbon_r3_p1_2_unaccepted_fresh_or_duplicate_fills_floor_fill_px_and_fence() {
    let cfg = test_core_cfg();
    let obs = |bo: &mut BookOrderState, now: u64, bk: &NormalizedLegBook| {
        record_trusted_hedge_quote(&cfg, now, bk, &mut bo.hedge_quote, &mut bo.last_mid)
    };
    let (inv, reg) = (LegQuoteOrder::InvalidBook, LegQuoteOrder::TimeRegressed);

    // Trace A: Fresh quote rejected by max_pinned_or_surpassed_receipt_ms() must fence & floor.
    let (mut a, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut a, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
    a.record_traded_book(
        LegRole::Hedge,
        &mk_book(11_100, 10_520, 10000, 10002),
        inv,
        10_520,
        &mut p_rx,
        &mut h_rx,
    );
    let q_behind = mk_book(10_460, 10_450, 10070, 10072);
    let ord = obs(&mut a, 10_550, &q_behind);
    assert!(matches!(
        ord,
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 10_450
        }
    ));
    a.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &q_behind,
        ord,
        10_550,
        10_760,
        Some(Decimal::new(12000, 2)),
    );
    assert!((a.last_mid.mid_px - 120.00).abs() < 1e-9);
    assert!(a.last_mid.valid_window(&cfg).is_none());
    obs(&mut a, 10_850, &mk_book(11_150, 10_650, 10000, 10002));
    assert!((a.last_mid.mid_px - 120.00).abs() < 1e-9);
    assert!(a.last_mid.valid_window(&cfg).is_none());

    // Trace B (+ leftover valid_window_cap variant): unhealed TimeRegressed pin promoted as
    // SameSourceDuplicate with eff_rx < last_mid.receipt_ms must fence & floor even if cap is Some.
    for with_prior_cap in [false, true] {
        let (mut b, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
        obs(&mut b, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
        if with_prior_cap {
            let b1 = mk_book(10_700, 10_390, 10000, 10002);
            b.record_traded_book(LegRole::Hedge, &b1, inv, 10_450, &mut p_rx, &mut h_rx);
            b.constrain_hedge_valuation_from_fill(
                &cfg,
                LegRole::Hedge,
                &b1,
                inv,
                10_450,
                10_460,
                Some(Decimal::new(10002, 2)),
            );
            obs(&mut b, 10_470, &mk_book(10_700, 10_470, 10000, 10002));
            assert!(b.last_mid.valid_window_cap.is_some());
        } else {
            obs(&mut b, 10_480, &mk_book(10_300, 10_480, 10000, 10002));
        }
        let pin_rx = if with_prior_cap { 10_395 } else { 10_380 };
        b.record_traded_book(
            LegRole::Hedge,
            &mk_book(10_800, pin_rx, 10070, 10072),
            reg,
            10_500,
            &mut p_rx,
            &mut h_rx,
        );
        let p_repoll = mk_book(10_800, 10_600, 10070, 10072);
        let ord = obs(&mut b, 10_600, &p_repoll);
        assert_eq!(
            ord,
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms: pin_rx
            }
        );
        b.constrain_hedge_valuation_from_fill(
            &cfg,
            LegRole::Hedge,
            &p_repoll,
            ord,
            10_600,
            10_760,
            Some(Decimal::new(12000, 2)),
        );
        assert!((b.last_mid.mid_px - 120.00).abs() < 1e-9);
        assert!(b.last_mid.valid_window(&cfg).is_none());
    }

    // Same-source duplicate of older last_mid while a later-receipt pin is resident must also fence.
    let (mut c, mut p_rx, mut h_rx) = (BookOrderState::default(), 0_u64, 0_u64);
    obs(&mut c, 10_400, &mk_book(10_300, 10_400, 10000, 10002));
    c.record_traded_book(
        LegRole::Hedge,
        &mk_book(10_900, 10_520, 15000, 15002),
        inv,
        10_520,
        &mut p_rx,
        &mut h_rx,
    );
    let a_dup = mk_book(10_300, 10_550, 10000, 10002);
    let ord = obs(&mut c, 10_550, &a_dup);
    c.constrain_hedge_valuation_from_fill(
        &cfg,
        LegRole::Hedge,
        &a_dup,
        ord,
        10_550,
        10_760,
        Some(Decimal::new(16000, 2)),
    );
    assert!((c.last_mid.mid_px - 160.00).abs() < 1e-9);
    assert!(c.last_mid.valid_window(&cfg).is_none());
}
