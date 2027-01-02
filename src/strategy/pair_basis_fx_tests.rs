use super::*;
use aleph_domain::VirtualClock;

type FxPersistenceCase<'a> = (&'a str, &'a [(u64, Option<f64>)], Option<u64>, u64);

#[tokio::test]
async fn invalid_fx_resets_and_blocks_cross_currency_entry_persistence_six_cases() {
    // At the 249/250 ms boundary, wall-clock time spent fetching simulated
    // books must not contribute to the synthetic persistence interval.
    for dry_run in [true, false] {
        // Case 1: unsampled until 250ms -> arms at 250, still waiting at 499, enters at 500.
        // Case 2: healthy at 0ms -> enters at 250.
        // Cases 3/4/5: missing, depeg (50bp), or mid-window FX loss -> resets persistence,
        //              re-arms at 250ms, still waiting at 499ms, enters at 500ms, never pollutes best edge.
        // Case 6: missing at 0ms and 250ms -> blocked both times, zero entries, zero valid obs.
        let cases: &[FxPersistenceCase<'_>] = &[
            (
                "unsampled_then_healthy",
                &[(250, Some(1.0)), (499, Some(1.0)), (500, Some(1.0))],
                Some(500),
                0,
            ),
            (
                "healthy_0_and_250",
                &[(0, Some(1.0)), (249, Some(1.0)), (250, Some(1.0))],
                Some(250),
                0,
            ),
            (
                "missing_0_healthy_250",
                &[
                    (0, None),
                    (250, Some(1.0)),
                    (499, Some(1.0)),
                    (500, Some(1.0)),
                ],
                Some(500),
                1,
            ),
            (
                "depeg_0_healthy_250",
                &[
                    (0, Some(0.995)),
                    (250, Some(1.0)),
                    (499, Some(1.0)),
                    (500, Some(1.0)),
                ],
                Some(500),
                1,
            ),
            (
                "healthy_0_missing_125_healthy_250",
                &[
                    (0, Some(1.0)),
                    (125, None),
                    (250, Some(1.0)),
                    (499, Some(1.0)),
                    (500, Some(1.0)),
                ],
                Some(500),
                1,
            ),
            ("missing_0_and_250", &[(0, None), (250, None)], None, 2),
        ];
        for &(label, steps, enter_at, min_fx_blocks) in cases {
            let arcus = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
            let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
            let mut cfg = mk_cfg(arcus.clone(), xyz.clone(), dry_run);
            cfg.persist_ms = 250;
            let p = SimVenuePort::new(arcus, 500.0).expect("primary");
            let h = SimVenuePort::new(xyz, 500.0).expect("hedge");
            let mut coord = PairBasisCoordinator::new(
                cfg,
                p.clone(),
                h.clone(),
                1000.0,
                utc_day_from_ms(T0),
                None,
            )
            .expect("coordinator");

            for &(elapsed, primary_usd) in steps {
                let now = T0 + elapsed;
                p.set_book(book(now, "99.98", "100.00"));
                h.set_book(book(now, "100.20", "100.22"));
                let fx = primary_usd.map(|px| FxQuote::new(px, 1.0, now));
                let outcome = coord
                    .step_live(&VirtualClock::new(now), |_, _, _| fx, |_| None)
                    .await
                    .expect("step");
                if Some(elapsed) == enter_at {
                    if dry_run {
                        assert!(
                            matches!(
                                outcome,
                                PairStepOutcome::ShadowSignal {
                                    action_kind: "enter_pair_ioc",
                                    ..
                                }
                            ),
                            "{label} dry={dry_run} @ {elapsed}ms: {outcome:?}"
                        );
                    } else {
                        assert!(
                            matches!(
                                outcome,
                                PairStepOutcome::PairedExecuted { kind: "enter", .. }
                            ),
                            "{label} dry={dry_run} @ {elapsed}ms: {outcome:?}"
                        );
                    }
                } else {
                    assert!(
                        matches!(outcome, PairStepOutcome::Hold { .. }),
                        "{label} dry={dry_run} @ {elapsed}ms: {outcome:?}"
                    );
                    assert_eq!(coord.metrics().signals_enter, 0, "{label} @ {elapsed}ms");
                }
            }
            assert_eq!(
                coord.metrics().fx_blocks,
                min_fx_blocks,
                "{label} dry={dry_run}"
            );
            if enter_at.is_none() {
                assert_eq!(coord.metrics().valid_observations, 0, "{label}");
                assert_eq!(coord.metrics().best_long_primary_edge_bp, 0.0, "{label}");
            }
        }
    }
}

#[tokio::test]
async fn same_currency_persist_and_zero_persist_and_open_exit_under_missing_fx_remain_intact() {
    // 1. Same-currency pair with persist_ms=250 enters normally without FX.
    let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let ent = mk_spec(VenueKind::Entropy, "io:NVDA", 0.30, 0.90, 0);
    let mut same_cfg = mk_cfg(xyz.clone(), ent.clone(), false);
    same_cfg.persist_ms = 250;
    let sp = SimVenuePort::new(xyz, 500.0).unwrap();
    let sh = SimVenuePort::new(ent, 500.0).unwrap();
    let mut same_coord = PairBasisCoordinator::new(
        same_cfg,
        sp.clone(),
        sh.clone(),
        1000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    for (elapsed, should_enter) in [(0, false), (249, false), (250, true)] {
        let now = T0 + elapsed;
        sp.set_book(book(now, "99.98", "100.00"));
        sh.set_book(book(now, "100.20", "100.22"));
        let out = same_coord
            .step_live(&VirtualClock::new(now), |_, _, _| None, |_| None)
            .await
            .unwrap();
        assert_eq!(
            matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
            should_enter,
            "{elapsed}ms: {out:?}"
        );
    }

    // 2. Cross-currency pair with persist_ms=0 enters immediately on valid FX; voluntary normal
    //    exit before max_hold_ms MUST hold under missing FX (no phantom 1:1 parity exit), while
    //    mandatory timeout exit under missing FX still executes cleanly to flat.
    let arcus = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let xyz2 = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let cfg = mk_cfg(arcus.clone(), xyz2.clone(), false);
    let max_hold_ms = cfg.max_hold_ms;
    let p = SimVenuePort::new(arcus, 500.0).unwrap();
    let h = SimVenuePort::new(xyz2, 500.0).unwrap();
    p.set_book(book(T0, "99.98", "100.00"));
    h.set_book(book(T0, "100.20", "100.22"));
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(T0), None)
            .unwrap();
    let entry = coord
        .step(T0, Some(FxQuote::new(1.0, 1.0, T0)), SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        entry,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert!(p.position() > Decimal::ZERO && h.position() < Decimal::ZERO);

    let exit_at = T0 + 250;
    p.set_book(book(exit_at, "100.15", "100.17"));
    h.set_book(book(exit_at, "100.00", "100.02"));
    let blocked_voluntary = coord
        .step(exit_at, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(
        matches!(blocked_voluntary, PairStepOutcome::Hold { ref reason } if reason == "voluntary_exit_fx_untrusted"),
        "voluntary normal exit must not fire on 1:1 parity fallback: {blocked_voluntary:?}"
    );
    assert!(p.position() > Decimal::ZERO && h.position() < Decimal::ZERO);

    let timeout_at = T0 + max_hold_ms + 5_000;
    p.set_book(book(timeout_at, "100.15", "100.17"));
    h.set_book(book(timeout_at, "100.00", "100.02"));
    let exit = coord
        .step(timeout_at, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(
        matches!(exit, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
        "mandatory timeout exit must remain unblocked under missing FX: {exit:?}"
    );
    assert_eq!(p.position(), Decimal::ZERO);
    assert_eq!(h.position(), Decimal::ZERO);
}

#[tokio::test]
async fn book_fetch_errors_reset_entry_persistence_across_fx_states_and_modes() {
    const T0: u64 = 1_780_000_000_000;
    for dry_run in [true, false] {
        for (label, clear_p, clear_h, fx_at_err, expected_prefix) in [
            (
                "primary_err_fx_ok",
                true,
                false,
                true,
                "primary_book_error:",
            ),
            (
                "primary_err_fx_missing",
                true,
                false,
                false,
                "primary_book_error:",
            ),
            ("hedge_err_fx_ok", false, true, true, "hedge_book_error:"),
            (
                "hedge_err_fx_missing",
                false,
                true,
                false,
                "hedge_book_error:",
            ),
            ("both_err_fx_ok", true, true, true, "primary_book_error:"),
            (
                "both_err_fx_missing",
                true,
                true,
                false,
                "primary_book_error:",
            ),
        ] {
            let arcus = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
            let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
            let mut cfg = mk_cfg(arcus.clone(), xyz.clone(), dry_run);
            cfg.persist_ms = 250;
            let p = SimVenuePort::new(arcus, 500.0).unwrap();
            let h = SimVenuePort::new(xyz, 500.0).unwrap();
            let mut coord = PairBasisCoordinator::new(
                cfg,
                p.clone(),
                h.clone(),
                1000.0,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap();

            // t=0: healthy books + valid FX arms persistence.
            p.set_book(book(T0, "99.98", "100.00"));
            h.set_book(book(T0, "100.20", "100.22"));
            let arm = coord
                .step(T0, Some(FxQuote::new(1.0, 1.0, T0)), SessionRegime::UsRth)
                .await
                .unwrap();
            assert!(
                matches!(arm, PairStepOutcome::Hold { .. }),
                "{label} dry_run={dry_run} t=0: {arm:?}"
            );

            // t=125: leg book fetch error must reset entry persistence.
            let t_err = T0 + 125;
            if clear_p {
                p.clear_book();
            } else {
                p.set_book(book(t_err, "99.98", "100.00"));
            }
            if clear_h {
                h.clear_book();
            } else {
                h.set_book(book(t_err, "100.20", "100.22"));
            }
            let err_out = coord
                .step(
                    t_err,
                    fx_at_err.then(|| FxQuote::new(1.0, 1.0, t_err)),
                    SessionRegime::UsRth,
                )
                .await
                .unwrap();
            match &err_out {
                PairStepOutcome::Hold { reason } => assert!(
                    reason.starts_with(expected_prefix),
                    "{label} dry_run={dry_run}: {reason}"
                ),
                other => {
                    panic!("{label} dry_run={dry_run}: expected book error Hold, got {other:?}")
                }
            }
            assert_eq!(coord.metrics().book_errors, 1);

            // t=250 recovery: MUST re-arm (not enter immediately), wait at 499ms, enter at 500ms.
            for (elapsed, should_enter) in [(250, false), (499, false), (500, true)] {
                let now = T0 + elapsed;
                p.set_book(book(now, "99.98", "100.00"));
                h.set_book(book(now, "100.20", "100.22"));
                let out = coord
                    .step(now, Some(FxQuote::new(1.0, 1.0, now)), SessionRegime::UsRth)
                    .await
                    .unwrap();
                let entered = matches!(
                    out,
                    PairStepOutcome::PairedExecuted { kind: "enter", .. }
                        | PairStepOutcome::ShadowSignal {
                            action_kind: "enter_pair_ioc",
                            ..
                        }
                );
                assert_eq!(
                    entered, should_enter,
                    "{label} dry_run={dry_run} elapsed={elapsed}: {out:?}"
                );
            }
        }
    }

    // Open-position voluntary exit still succeeds right after a transient book fetch error once
    // fresh FX is supplied (while holding on missing FX prior to max_hold_ms).
    let arcus = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let cfg = mk_cfg(arcus.clone(), xyz.clone(), false);
    let p = SimVenuePort::new(arcus, 500.0).unwrap();
    let h = SimVenuePort::new(xyz, 500.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(T0), None)
            .unwrap();
    p.set_book(book(T0, "99.98", "100.00"));
    h.set_book(book(T0, "100.20", "100.22"));
    assert!(matches!(
        coord
            .step(T0, Some(FxQuote::new(1.0, 1.0, T0)), SessionRegime::UsRth)
            .await
            .unwrap(),
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    p.clear_book();
    assert!(matches!(
        coord
            .step(T0 + 50, None, SessionRegime::UsRth)
            .await
            .unwrap(),
        PairStepOutcome::Hold { .. }
    ));
    p.set_book(book(T0 + 100, "100.15", "100.17"));
    h.set_book(book(T0 + 100, "100.00", "100.02"));
    assert!(matches!(
        coord
            .step(
                T0 + 100,
                Some(FxQuote::new(1.0, 1.0, T0 + 100)),
                SessionRegime::UsRth
            )
            .await
            .unwrap(),
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
}

#[tokio::test]
async fn rejected_books_never_prove_readiness_corrupt_valuation_or_bypass_portfolio_caps() {
    use crate::runtime::pair_basis_portfolio::shadow::{
        PortfolioShadowSlotReport, build_portfolio_shadow_report,
    };
    use crate::runtime::pair_basis_portfolio::{
        SiblingBudgetSnapshot, portfolio_notional_entry_block_reason,
    };
    use std::collections::BTreeMap;

    const T0: u64 = 1_780_000_000_000;
    let mk_book_times = |bid: &str, ask: &str, rx_ms: u64, src_ms: u64| NormalizedLegBook {
        bid_px: bid.parse().unwrap(),
        bid_sz: Decimal::new(50, 0),
        ask_px: ask.parse().unwrap(),
        ask_sz: Decimal::new(50, 0),
        receipt_ms: rx_ms,
        source_ms: src_ms,
        bids: Vec::new(),
        asks: Vec::new(),
    };

    // 1. Invalid-only single frames (stale receipt, future receipt, stale source) must record
    //    zero valid observations, zero edge pollution, and readiness_eligible=false.
    for (label, p_book, h_book) in [
        (
            "stale_primary_receipt",
            mk_book_times("99.98", "100.00", T0 - 5_001, T0 - 5_001),
            mk_book_times("100.20", "100.22", T0, T0),
        ),
        (
            "future_primary_receipt",
            mk_book_times("99.98", "100.00", T0 + 250, T0),
            mk_book_times("100.20", "100.22", T0, T0),
        ),
        (
            "stale_primary_source",
            mk_book_times("99.98", "100.00", T0, T0 - 60_000),
            mk_book_times("100.20", "100.22", T0, T0),
        ),
        (
            "stale_hedge_source",
            mk_book_times("99.98", "100.00", T0, T0),
            mk_book_times("100.20", "100.22", T0, T0 - 60_000),
        ),
    ] {
        let arcus = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
        let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
        let cfg = mk_cfg(arcus.clone(), xyz.clone(), true);
        let p = SimVenuePort::new(arcus, 500.0).unwrap();
        let h = SimVenuePort::new(xyz, 500.0).unwrap();
        p.set_book(p_book);
        h.set_book(h_book);
        let mut coord =
            PairBasisCoordinator::new(cfg, p, h, 1000.0, utc_day_from_ms(T0), None).unwrap();
        let out = coord
            .step(T0, Some(FxQuote::new(1.0, 1.0, T0)), SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { .. }),
            "{label}: {out:?}"
        );
        assert_eq!(coord.metrics().valid_observations, 0, "{label}");
        assert_eq!(coord.metrics().best_long_primary_edge_bp, 0.0, "{label}");
        assert_eq!(coord.metrics().best_short_primary_edge_bp, 0.0, "{label}");
        let rep = build_portfolio_shadow_report(
            "invalid_book_shadow",
            1,
            "live_public_fx_feed",
            false,
            vec![PortfolioShadowSlotReport {
                pair_id: "arcus_xyz_nvda".to_owned(),
                primary: "arcus:NVDA-USD".to_owned(),
                hedge: "tradexyz:xyz:NVDA".to_owned(),
                rt_taker_fee_bps: 3.15,
                best_edge_bp: 0.0,
                fx_block_reasons: BTreeMap::new(),
                last_fx_block_reason: None,
                budget_block_reasons: BTreeMap::new(),
                metrics: coord.metrics().clone(),
                primary_shm_hits: 0,
                primary_rest_fallbacks: 0,
                hedge_shm_hits: 0,
                hedge_rest_fallbacks: 0,
            }],
        );
        assert!(
            !rep.readiness_eligible,
            "{label}: invalid book must not prove readiness"
        );
    }

    // 2. Open position (0.19 @ mid=100.21 => $19.0399): stale hedge source book (mid=80, src 60s old)
    //    must NEVER corrupt open_notional_usd to $15.2000 or pollute best_short_primary_edge_bp.
    let arcus0 = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let xyz0 = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let mut cfg0 = mk_cfg(arcus0.clone(), xyz0.clone(), false);
    cfg0.clip_usd = 19.1;
    cfg0.max_notional_usd = 20.0;
    let p0 = SimVenuePort::new(arcus0, 500.0).unwrap();
    let h0 = SimVenuePort::new(xyz0, 500.0).unwrap();
    p0.set_book(mk_book_times("99.98", "100.00", T0, T0));
    h0.set_book(mk_book_times("100.20", "100.22", T0, T0));
    let mut slot0 = PairBasisCoordinator::new(
        cfg0,
        p0.clone(),
        h0.clone(),
        1000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    let entered = slot0
        .step(T0, Some(FxQuote::new(1.0, 1.0, T0)), SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        entered,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let expected_notional = 0.19 * 100.21;
    let expected_short_edge = ((99.98 - 100.22) / 100.22) * 10_000.0;
    assert!((slot0.open_notional_usd() - expected_notional).abs() < 1e-4);
    assert_eq!(slot0.metrics().valid_observations, 1);
    assert!((slot0.metrics().best_short_primary_edge_bp - expected_short_edge).abs() < 1e-3);

    // Inject stale-source hedge frame with mid=80.0 (receipt fresh, source 60s old).
    let t_bad = T0 + 100;
    p0.set_book(mk_book_times("99.98", "100.00", t_bad, t_bad));
    h0.set_book(mk_book_times("79.99", "80.01", t_bad, t_bad - 60_000));
    let bad_out = slot0
        .step(
            t_bad,
            Some(FxQuote::new(1.0, 1.0, t_bad)),
            SessionRegime::UsRth,
        )
        .await
        .unwrap();
    assert_eq!(
        bad_out,
        PairStepOutcome::Hold {
            reason: "stale_hedge_source_book".to_owned()
        }
    );
    assert!(
        (slot0.open_notional_usd() - expected_notional).abs() < 1e-4,
        "stale hedge must not corrupt valuation: {}",
        slot0.open_notional_usd()
    );
    assert_eq!(slot0.metrics().valid_observations, 1);
    assert!(
        (slot0.metrics().best_short_primary_edge_bp - expected_short_edge).abs() < 1e-3,
        "stale hedge must not pollute best_short_primary_edge_bp: {}",
        slot0.metrics().best_short_primary_edge_bp
    );

    // 3. Second-slot boundary cap ($36.0 cap, slot1 clip $20.0): true $19.0399 blocks slot1,
    //    valuation expiry past max_hedge_book_age_ms blocks even under $100 cap, and a fresh
    //    hedge book (even while FX is missing!) restores valuation freshness.
    let arcus1 = mk_spec(VenueKind::Arcus, "AAPL-USD", 0.0, 2.25, 0);
    let xyz1 = mk_spec(VenueKind::TradeXyz, "xyz:AAPL", 0.30, 0.90, 0);
    let mut cfg1 = mk_cfg(arcus1.clone(), xyz1.clone(), false);
    cfg1.pair_id = "arcus_xyz_aapl".to_owned();
    cfg1.clip_usd = 20.0;
    let p1 = SimVenuePort::new(arcus1, 500.0).unwrap();
    let h1 = SimVenuePort::new(xyz1, 500.0).unwrap();
    let slot1 = PairBasisCoordinator::new(cfg1, p1, h1, 1000.0, utc_day_from_ms(T0), None).unwrap();
    let mut coords = [slot0, slot1];

    // At t_bad (within max_hedge_book_age_ms): cap $36.0 MUST block slot1 ($19.0399 + $20 > $36).
    let eval_slot1 = |coords: &[PairBasisCoordinator<SimVenuePort, SimVenuePort>]| {
        let snap = SiblingBudgetSnapshot::capture(
            coords,
            1,
            coords[1].config().primary.venue.as_str(),
            coords[1].config().hedge.venue.as_str(),
        );
        snap.with_slot(coords[1].slot_valuation())
    };
    let (win_fresh, agg_fresh, _, _) = eval_slot1(&coords);
    assert_eq!(
        portfolio_notional_entry_block_reason(win_fresh, t_bad, agg_fresh, 20.0, 36.0, true, true),
        Some("portfolio_notional_cap")
    );
    assert_eq!(
        portfolio_notional_entry_block_reason(win_fresh, t_bad, agg_fresh, 20.0, 100.0, true, true),
        None
    );

    // At T0 + 5_500 (past 5_000ms max_hedge_book_age_ms without refresh): even $100 cap MUST fail closed!
    let t_expired = T0 + 5_500;
    assert!(!coords[0].open_valuation_fresh_at(t_expired));
    assert_eq!(
        portfolio_notional_entry_block_reason(
            win_fresh, t_expired, agg_fresh, 20.0, 100.0, true, true
        ),
        Some("stale_open_position_valuation")
    );

    // Recovery at T0 + 5_600: fresh hedge book updates valuation EVEN WHEN FX is missing!
    let t_rec = T0 + 5_600;
    p0.set_book(mk_book_times("99.98", "100.00", t_rec, t_rec));
    h0.set_book(mk_book_times("100.20", "100.22", t_rec, t_rec));
    let _ = coords[0]
        .step(t_rec, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(coords[0].open_valuation_fresh_at(t_rec));
    let (win_rec, agg_rec, _, _) = eval_slot1(&coords);
    assert_eq!(
        portfolio_notional_entry_block_reason(win_rec, t_rec, agg_rec, 20.0, 100.0, true, true),
        None
    );
    assert_eq!(
        portfolio_notional_entry_block_reason(win_rec, t_rec, agg_rec, 20.0, 36.0, true, true),
        Some("portfolio_notional_cap")
    );
}

#[tokio::test]
async fn same_slot_revaluation_refreshes_portfolio_and_both_venue_caps_before_entry() {
    use crate::runtime::pair_basis_portfolio::{
        SiblingBudgetSnapshot, portfolio_notional_entry_block_reason,
    };
    use aleph_domain::VirtualClock;

    const T0: u64 = 1_780_000_000_000;
    for (label, portfolio_cap, p_venue_cap, h_venue_cap) in [
        ("portfolio_cap_breached_by_revaluation", 51.0, 100.0, 100.0),
        (
            "primary_venue_cap_breached_by_revaluation",
            100.0,
            51.0,
            100.0,
        ),
        (
            "hedge_venue_cap_breached_by_revaluation",
            100.0,
            100.0,
            51.0,
        ),
    ] {
        let arcus0 = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
        let xyz0 = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
        let mut cfg0 = mk_cfg(arcus0.clone(), xyz0.clone(), false);
        cfg0.max_notional_usd = 60.0;
        cfg0.max_total_notional_usd = 60.0;
        let p0 = SimVenuePort::new(arcus0, 500.0).unwrap();
        let h0 = SimVenuePort::new(xyz0, 500.0).unwrap();
        p0.set_book(book(T0, "99.98", "100.00"));
        h0.set_book(book(T0, "100.20", "100.22"));
        let coord0 = PairBasisCoordinator::new(
            cfg0,
            p0.clone(),
            h0.clone(),
            1000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();

        // Include a real open sibling slot (~$10.42) so SiblingBudgetSnapshot::capture exercises
        // non-empty sibling aggregation combined with active-slot post-book revaluation.
        let arcus1 = mk_spec(VenueKind::Arcus, "AAPL-USD", 0.0, 2.25, 0);
        let xyz1 = mk_spec(VenueKind::TradeXyz, "xyz:AAPL", 0.30, 0.90, 0);
        let mut cfg1 = mk_cfg(arcus1.clone(), xyz1.clone(), false);
        cfg1.pair_id = "arcus_xyz_aapl_sib".to_owned();
        cfg1.clip_usd = 10.5;
        let p1 = SimVenuePort::new(arcus1, 500.0).unwrap();
        let h1 = SimVenuePort::new(xyz1, 500.0).unwrap();
        p1.set_book(book(T0, "99.98", "100.00"));
        h1.set_book(book(T0, "100.20", "100.22"));
        let coord1 =
            PairBasisCoordinator::new(cfg1, p1, h1, 1000.0, utc_day_from_ms(T0), None).unwrap();

        let mut coords = [coord0, coord1];
        let fx = |now| Some(FxQuote::new(1.0, 1.0, now));
        for (i, c) in coords.iter_mut().enumerate() {
            let opened = c.step(T0, fx(T0), SessionRegime::UsRth).await.unwrap();
            assert!(
                matches!(
                    opened,
                    PairStepOutcome::PairedExecuted { kind: "enter", .. }
                ),
                "{label} slot {i}: {opened:?}"
            );
        }

        let at = T0 + 100;
        let old_total = coords[0].open_notional_usd() + coords[1].open_notional_usd();
        let siblings = SiblingBudgetSnapshot::capture(
            &coords,
            0,
            coords[0].config().primary.venue.as_str(),
            coords[0].config().hedge.venue.as_str(),
        );
        // Pre-rally total (~$30.36) + $20 <= $51, post-rally (~$32.35) + $20 > $51.
        assert!(old_total + 20.0 <= 51.0, "{label}: old_total={old_total}");
        assert!(
            siblings.agg_notional > 10.0,
            "{label}: sibling must be open"
        );
        p0.set_book(book(at, "109.98", "110.00"));
        h0.set_book(book(at, "110.20", "110.22"));
        let before = p0.submitted_orders().len() + h0.submitted_orders().len();
        let outcome = coords[0]
            .step_live_with_valuation(
                &VirtualClock::new(at),
                |_, _, now| fx(now),
                |now, slot_val| {
                    let (win, agg, p_open, h_open) = siblings.with_slot(slot_val);
                    portfolio_notional_entry_block_reason(
                        win,
                        now,
                        agg,
                        20.0,
                        portfolio_cap,
                        p_open + 20.0 <= p_venue_cap + 1e-6,
                        h_open + 20.0 <= h_venue_cap + 1e-6,
                    )
                },
            )
            .await
            .unwrap();
        assert_eq!(
            outcome,
            PairStepOutcome::Hold {
                reason: "portfolio_notional_cap".to_owned()
            },
            "{label}: refreshed same-slot + sibling valuation must block over-cap scale-in"
        );
        assert_eq!(
            p0.submitted_orders().len() + h0.submitted_orders().len(),
            before,
            "{label}: zero orders may be submitted"
        );
        assert!(
            coords[0].open_notional_usd() > 21.0 && coords[0].open_notional_usd() < 23.0,
            "{label}: open_notional_usd should reflect refreshed mid without added exposure: {}",
            coords[0].open_notional_usd()
        );

        // Open-position paired exit at the higher price still executes cleanly even under tight cap.
        let t_exit = at + 100;
        p0.set_book(book(t_exit, "110.15", "110.17"));
        h0.set_book(book(t_exit, "110.00", "110.02"));
        let exited = coords[0]
            .step_live_with_valuation(
                &VirtualClock::new(t_exit),
                |_, _, now| fx(now),
                |now, slot_val| {
                    let (win, agg, p_open, h_open) = siblings.with_slot(slot_val);
                    portfolio_notional_entry_block_reason(
                        win,
                        now,
                        agg,
                        20.0,
                        portfolio_cap,
                        p_open + 20.0 <= p_venue_cap + 1e-6,
                        h_open + 20.0 <= h_venue_cap + 1e-6,
                    )
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(exited, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
            "{label}: open-position exit must remain unblocked: {exited:?}"
        );
        assert!(
            p0.position() < Decimal::new(199, 3),
            "{label}: position should reduce"
        );
        assert_eq!(
            p0.position() + h0.position(),
            Decimal::ZERO,
            "{label}: legs remain delta-neutral"
        );
    }
}
