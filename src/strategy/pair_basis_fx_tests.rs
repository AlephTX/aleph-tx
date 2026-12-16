use super::*;

type FxPersistenceCase<'a> = (&'a str, &'a [(u64, Option<f64>)], Option<u64>, u64);

#[tokio::test]
async fn invalid_fx_resets_and_blocks_cross_currency_entry_persistence_six_cases() {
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
                    .step(now, fx, SessionRegime::UsRth)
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
            .step(now, None, SessionRegime::UsRth)
            .await
            .unwrap();
        assert_eq!(
            matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
            should_enter,
            "{elapsed}ms: {out:?}"
        );
    }

    // 2. Cross-currency pair with persist_ms=0 enters immediately on valid FX, then exits cleanly under missing FX.
    let arcus = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let xyz2 = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let cfg = mk_cfg(arcus.clone(), xyz2.clone(), false);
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
    let exit = coord
        .step(exit_at, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(
        matches!(exit, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
        "{exit:?}"
    );
    assert_eq!(p.position(), Decimal::ZERO);
    assert_eq!(h.position(), Decimal::ZERO);
}
