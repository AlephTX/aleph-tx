use super::*;
use anyhow::Result;

#[tokio::test]
async fn live_equity_exit_calendar_and_wire_identity() -> Result<()> {
    use aleph_domain::VirtualClock;
    use chrono::DateTime;
    for (iso, rth) in [
        ("2026-12-23T14:29:59.999Z", false),
        ("2026-12-23T14:30:00Z", true),
        ("2026-12-23T20:59:59.999Z", true),
        ("2026-12-23T21:00:00Z", false),
        ("2026-12-24T17:59:59.999Z", true),
        ("2026-12-24T18:00:00Z", false),
        ("2026-12-24T19:00:00Z", false),
        ("2026-12-25T15:00:00Z", false),
        ("2026-12-26T15:00:00Z", false),
        ("2026-03-09T13:30:00Z", true),
        ("2026-07-06T20:00:00Z", false),
    ] {
        let t = DateTime::parse_from_rfc3339(iso)?.timestamp_millis() as u64;
        for (flag, live, stock, dry) in [
            (true, true, true, false),
            (false, true, true, false),
            (true, false, true, false),
            (true, true, false, false),
            (true, true, true, true),
        ] {
            let mut primary = spec(VenueKind::TradeXyz, "xyz:MU");
            let mut hedge = spec(VenueKind::Entropy, "io:MU");
            if !stock {
                primary.asset_class = "crypto".into();
                hedge.asset_class = "crypto".into();
            }
            let mut cfg = mk_test_cfg("calendar", primary.clone(), hedge.clone(), dry);
            cfg.max_order_usd = 40.;
            cfg.passive_exit_wait_ms = 250;
            cfg.passive_exit_disable_during_us_rth = flag;
            let p = SimVenuePort::new(primary, 100.)?;
            let h = SimVenuePort::new(hedge, 100.)?;
            let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200., 20000, None)?;
            let pos = Decimal::new(2, 1);
            c.core
                .reconcile_positions(pos, -pos, t - 100, t - 100, t - 100);
            p.set_position(pos);
            h.set_position(-pos);
            p.set_book(book(t, "100.005", "100.025"));
            h.set_book(book(t, "99.99", "100.00"));
            let exit = if live {
                c.step_live(&VirtualClock::new(t), |_, _, _| None, |_| None)
                    .await?
            } else {
                c.step(t, None, SessionRegime::UsRth).await?
            };
            let expected = if !live {
                true
            } else if stock {
                rth
            } else {
                crate::strategy::basis_core::session_regime_at(t) == SessionRegime::UsRth
            };
            let passive = !(expected && flag);
            assert_eq!(c.metrics().passive_exit_ioc_bypasses, 0);
            let route = c.route.candidate.as_ref().expect("expected exit plan");
            assert_eq!(
                route.plan,
                Some(if passive { "post_only" } else { "ioc" }),
                "{iso} {exit:?}"
            );
            if dry {
                assert!(matches!(exit, PairStepOutcome::ShadowSignal { .. }));
                assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
                assert_eq!(c.decision_range(), (1, 1, 1, 1));
            } else {
                assert!(
                    matches!(exit,PairStepOutcome::PairedExecuted{first_leg_passive,..} if first_leg_passive==passive),
                    "{iso} {exit:?}"
                );
                assert_eq!(c.decision_range(), (1, 1, 1, 3));
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn paired_arcus_exit_paths_only_switch_eligible_rth_orders() -> Result<()> {
    use aleph_domain::VirtualClock;
    use chrono::DateTime;
    // Identical inventory and tape in each arm. Exercise real planning and dispatch.
    // Deterministic sim fills are a routing control, never evidence of queue execution.
    for (ts, rth) in [
        ("2026-12-18T15:00:00Z", true),
        ("2026-12-18T21:00:00Z", false),
        ("2026-12-24T18:00:00Z", false),
        ("2026-12-25T15:00:00Z", false),
    ] {
        let t = DateTime::parse_from_rfc3339(ts)?.timestamp_millis() as u64;
        for (bid, ask, cross) in [("100.005", "100.025", false), ("100.05", "100.06", true)] {
            let mut baseline = None;
            for disable in [false, true] {
                let mut primary = spec(VenueKind::Arcus, "MU-USD");
                primary.settlement_currency = Some("USDG".to_owned());
                let hedge = spec(VenueKind::TradeXyz, "xyz:MU");
                let mut cfg = mk_test_cfg("rth", primary.clone(), hedge.clone(), false);
                cfg.max_order_usd = 50.;
                cfg.passive_exit_wait_ms = 3500;
                cfg.passive_exit_ioc_bypass_edge_bp = Some(2.);
                cfg.first_leg_override = Some(LegRole::Hedge);
                cfg.passive_exit_disable_during_us_rth = disable;
                let p = SimVenuePort::new(primary, 100.)?;
                let h = SimVenuePort::new(hedge, 100.)?;
                let pos = Decimal::new(2, 1);
                let mut c =
                    PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200., 20000, None)?;
                c.core
                    .reconcile_positions(pos, -pos, t - 100, t - 100, t - 100);
                p.set_position(pos);
                h.set_position(-pos);
                p.set_book(book(t, bid, ask));
                h.set_book(book(t, "99.99", "100.00"));
                let out = c
                    .step_live(
                        &VirtualClock::new(t),
                        |_, _, ts| Some(FxQuote::new(1., 1., ts)),
                        |_| None,
                    )
                    .await?;
                let passive = !cross && !(rth && disable);
                assert!(
                    matches!(out,PairStepOutcome::PairedExecuted{first_leg_passive,..} if first_leg_passive==passive),
                    "{ts} {out:?}"
                );
                let candidate = c.route.candidate.as_ref().unwrap();
                assert_eq!(candidate.bypass, cross && !(rth && disable));
                assert!(!candidate.timed_out);
                assert_eq!(
                    h.submitted_orders()[0].tif,
                    if passive {
                        OrderTimeInForce::PostOnly
                    } else {
                        OrderTimeInForce::Ioc
                    }
                );
                let wire = (p.submitted_orders(), h.submitted_orders());
                if !disable {
                    baseline = Some(wire)
                } else if !rth || cross {
                    assert_eq!(baseline, Some(wire));
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn timeout_deferrals_count_one_holding_and_stop_at_twice_twelve_hours() -> Result<()> {
    const T: u64 = 1_700_000_000_000;
    const HOLD: u64 = 12 * 3600 * 1000;
    for (ask, wide) in [("100.031", true), ("100.029", false)] {
        for age in [
            HOLD - 1,
            HOLD,
            HOLD + 1,
            2 * HOLD - 1,
            2 * HOLD,
            2 * HOLD + 1,
        ] {
            let primary = spec(VenueKind::TradeXyz, "xyz:MU");
            let hedge = spec(VenueKind::Entropy, "io:MU");
            let mut cfg = mk_test_cfg("guard", primary.clone(), hedge.clone(), false);
            cfg.max_order_usd = 50.;
            cfg.first_leg_override = Some(LegRole::Hedge);
            cfg.max_hold_ms = HOLD;
            cfg.timeout_exit_min_edge_bp = Some(-3.);
            let p = SimVenuePort::new(primary, 100.)?;
            let h = SimVenuePort::new(hedge, 100.)?;
            let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200., 20000, None)?;
            let pos = Decimal::new(2, 1);
            c.core.reconcile_positions(-pos, pos, T, T, T);
            p.set_position(-pos);
            h.set_position(pos);
            let now = T + age;
            p.set_book(book(now, "100.00", ask));
            h.set_book(book(now, "100.00", "100.01"));
            let out = c.step_virtual(now, None, SessionRegime::UsRth).await?;
            let defer = wide && (HOLD..2 * HOLD).contains(&age);
            assert_eq!(
                c.route.deferred_checks(),
                defer.then_some(1),
                "{age} {ask}: {out:?}"
            );
            assert_eq!(
                matches!(out, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
                age >= HOLD && !defer,
                "{age} {ask}: {out:?}"
            );
            if defer {
                p.set_position(Decimal::ZERO);
                h.set_position(Decimal::ZERO);
                c.reconcile_from_venues(now + 1).await?;
                assert_eq!(c.route.deferred_checks(), None);
            }
        }
    }
    Ok(())
}
