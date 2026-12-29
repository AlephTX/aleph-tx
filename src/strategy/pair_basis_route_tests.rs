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

#[tokio::test]
async fn leg2_liquidity_guard_downsizes_or_blocks_thin_and_stale_entries_while_exempting_exits()
-> Result<()> {
    use crate::strategy::pair_basis::Leg2LiquidityGuardConfig;
    use aleph_domain::VirtualClock;

    const T: u64 = 1_798_000_000_000;
    let mut primary = spec(VenueKind::Arcus, "COIN-USD");
    primary.settlement_currency = Some("USDG".to_owned());
    primary.taker_fee_bps = 2.25;
    primary.min_order_notional_usd = 5.0;
    let mut hedge = spec(VenueKind::TradeXyz, "xyz:COIN");
    hedge.taker_fee_bps = 0.90;
    hedge.min_order_notional_usd = 10.0;

    // Case 1 (W90 thin-book counterexample): requested clip=$20 (0.20 qty at $100),
    // Leg-2 (Arcus primary) has only 0.25 visible (1.25x coverage) on L1-only.
    // With min_coverage=2.0 / l1_only=3.0, safe_qty = floor(0.25/3) = 0.08 ($8 < $10 HL min)
    // -> must HOLD with `thin_leg2_entry_book` and submit ZERO orders to Leg-1!
    let mut cfg = mk_test_cfg("w90_thin_leg2", primary.clone(), hedge.clone(), false);
    cfg.entry_bp = 4.0;
    cfg.clip_usd = 20.0;
    cfg.max_order_usd = 50.0;
    cfg.first_leg_override = Some(LegRole::Hedge);
    cfg.leg2_liquidity_guard = Leg2LiquidityGuardConfig {
        enabled: true,
        min_coverage_ratio: 2.0,
        l1_only_min_coverage_ratio: 3.0,
        require_l2_depth: false,
        max_leg2_book_age_ms: 500,
        ..Default::default()
    };
    let p = SimVenuePort::new(primary.clone(), 100.0)?;
    let h = SimVenuePort::new(hedge.clone(), 100.0)?;
    let mut c = PairBasisCoordinator::new(cfg.clone(), p.clone(), h.clone(), 200.0, 20_000, None)?;
    // Wide positive edge (+20 bp: buy Arcus @ 100.00, sell XYZ @ 100.20)
    p.set_book(NormalizedLegBook::from_l1(
        T,
        T,
        Decimal::new(9995, 2),
        Decimal::new(50, 2),
        Decimal::new(10000, 2),
        Decimal::new(25, 2),
    )?);
    h.set_book(NormalizedLegBook::from_l1(
        T,
        T,
        Decimal::new(10020, 2),
        Decimal::new(500, 2),
        Decimal::new(10025, 2),
        Decimal::new(500, 2),
    )?);
    let out = c
        .step_live(
            &VirtualClock::new(T),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert_eq!(
        out,
        PairStepOutcome::Hold {
            reason: "thin_leg2_entry_book".to_owned()
        }
    );
    assert_eq!(c.metrics().leg2_liquidity_blocks, 1);
    assert!(h.submitted_orders().is_empty() && p.submitted_orders().is_empty());

    // Case 2: Multi-level L2 on Leg-2 with 0.30 total visible (0.15 @ 100.00 + 0.15 @ 100.02):
    // With min_coverage_ratio=2.0, safe_qty = floor(0.30 / 2.0) = 0.15 ($15 >= $10 HL min)
    // -> automatically down-sizes entry from 0.20 to 0.15 and executes both legs cleanly!
    let l2_primary = NormalizedLegBook {
        source_ms: T + 100,
        receipt_ms: T + 100,
        bid_px: Decimal::new(9995, 2),
        bid_sz: Decimal::new(50, 2),
        ask_px: Decimal::new(10000, 2),
        ask_sz: Decimal::new(15, 2),
        bids: vec![
            (Decimal::new(9995, 2), Decimal::new(50, 2)),
            (Decimal::new(9990, 2), Decimal::new(50, 2)),
        ],
        asks: vec![
            (Decimal::new(10000, 2), Decimal::new(15, 2)),
            (Decimal::new(10002, 2), Decimal::new(15, 2)),
        ],
    };
    p.set_book(l2_primary);
    h.set_book(NormalizedLegBook::from_l1(
        T + 100,
        T + 100,
        Decimal::new(10020, 2),
        Decimal::new(500, 2),
        Decimal::new(10025, 2),
        Decimal::new(500, 2),
    )?);
    let out_down = c
        .step_live(
            &VirtualClock::new(T + 100),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert!(
        matches!(
            out_down,
            PairStepOutcome::PairedExecuted {
                kind: "enter",
                first_filled,
                second_filled,
                ..
            } if first_filled == Decimal::new(15, 2) && second_filled == Decimal::new(15, 2)
        ),
        "expected down-sized 0.15 paired entry, got {out_down:?}"
    );
    let cand = c.route.candidate.as_ref().expect("route candidate");
    assert_eq!(cand.effective_quantity, Decimal::new(15, 2));
    assert_eq!(cand.leg2_visible_qty, Decimal::new(30, 2));
    assert!((cand.leg2_coverage_ratio - 2.0).abs() < 1e-6);

    // Case 3: Stale Leg-2 (> max_leg2_book_age_ms=500) blocks new entries (`stale_leg2_entry_book`),
    // while risk-reducing EXIT on an open position MUST remain 100% exempt even on thin L1 stale Leg-2!
    let mut cfg_stale = cfg.clone();
    cfg_stale.leg2_liquidity_guard.require_l2_depth = true;
    let p2 = SimVenuePort::new(primary.clone(), 100.0)?;
    let h2 = SimVenuePort::new(hedge.clone(), 100.0)?;
    let mut c2 = PairBasisCoordinator::new(cfg_stale, p2.clone(), h2.clone(), 200.0, 20_000, None)?;
    // Flat: Leg-2 book is 700ms old (> 500ms) -> blocked.
    p2.set_book(NormalizedLegBook::from_l1(
        T,
        T,
        Decimal::new(9995, 2),
        Decimal::new(500, 2),
        Decimal::new(10000, 2),
        Decimal::new(500, 2),
    )?);
    h2.set_book(NormalizedLegBook::from_l1(
        T + 700,
        T + 700,
        Decimal::new(10020, 2),
        Decimal::new(500, 2),
        Decimal::new(10025, 2),
        Decimal::new(500, 2),
    )?);
    let out_stale = c2
        .step_live(
            &VirtualClock::new(T + 700),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert_eq!(
        out_stale,
        PairStepOutcome::Hold {
            reason: "stale_leg2_entry_book".to_owned()
        }
    );

    // Fresh L1-only with `require_l2_depth = true` -> blocked (`leg2_l1_only_blocked`).
    p2.set_book(NormalizedLegBook::from_l1(
        T + 700,
        T + 700,
        Decimal::new(9995, 2),
        Decimal::new(500, 2),
        Decimal::new(10000, 2),
        Decimal::new(500, 2),
    )?);
    let out_l1 = c2
        .step_live(
            &VirtualClock::new(T + 700),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert_eq!(
        out_l1,
        PairStepOutcome::Hold {
            reason: "leg2_l1_only_blocked".to_owned()
        }
    );

    // Open position + L1-only thin (0.20 qty = 1.0x) + 700ms old Leg-2 -> EXIT MUST EXECUTE!
    let pos = Decimal::new(20, 2);
    let t_exit_base = T + 1_000;
    let p3 = SimVenuePort::new(primary, 100.0)?;
    let h3 = SimVenuePort::new(hedge, 100.0)?;
    let mut cfg_exit = cfg;
    cfg_exit.leg2_liquidity_guard.require_l2_depth = true;
    let mut c3 = PairBasisCoordinator::new(cfg_exit, p3.clone(), h3.clone(), 200.0, 20_000, None)?;
    c3.core
        .reconcile_positions(pos, -pos, t_exit_base, t_exit_base, t_exit_base);
    p3.set_position(pos);
    h3.set_position(-pos);
    p3.set_book(NormalizedLegBook::from_l1(
        t_exit_base,
        t_exit_base,
        Decimal::new(10010, 2),
        Decimal::new(20, 2),
        Decimal::new(10015, 2),
        Decimal::new(20, 2),
    )?);
    h3.set_book(NormalizedLegBook::from_l1(
        t_exit_base + 700,
        t_exit_base + 700,
        Decimal::new(10000, 2),
        Decimal::new(500, 2),
        Decimal::new(10005, 2),
        Decimal::new(500, 2),
    )?);
    let out_exit = c3
        .step_live(
            &VirtualClock::new(t_exit_base + 700),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert!(
        matches!(
            out_exit,
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                first_filled,
                second_filled,
                ..
            } if first_filled == pos && second_filled == pos
        ),
        "risk-reducing exit must remain exempt from Leg-2 entry liquidity guard: {out_exit:?}"
    );
    Ok(())
}

#[tokio::test]
async fn rth_open_blackout_and_leg2_jump_velocity_block_entries_while_exempting_exits_and_crypto()
-> Result<()> {
    use crate::strategy::pair_basis::Leg2LiquidityGuardConfig;
    use aleph_domain::VirtualClock;
    use chrono::DateTime;

    let mut primary = spec(VenueKind::Arcus, "META-USD");
    primary.settlement_currency = Some("USDG".to_owned());
    primary.taker_fee_bps = 2.25;
    primary.min_order_notional_usd = 5.0;
    let mut hedge = spec(VenueKind::TradeXyz, "xyz:META");
    hedge.taker_fee_bps = 0.90;
    hedge.min_order_notional_usd = 10.0;

    // 1) US RTH Opening-Auction Blackout: 2026-12-17 09:30:07.3 ET (exact W75 counterexample!)
    let t_open_7s =
        DateTime::parse_from_rfc3339("2026-12-17T14:30:07.300Z")?.timestamp_millis() as u64;
    let t_open_5m =
        DateTime::parse_from_rfc3339("2026-12-17T14:35:00.000Z")?.timestamp_millis() as u64;
    let t_holiday =
        DateTime::parse_from_rfc3339("2026-12-25T14:31:00.000Z")?.timestamp_millis() as u64;

    let mut cfg = mk_test_cfg("open_blackout", primary.clone(), hedge.clone(), false);
    cfg.entry_bp = 4.0;
    cfg.clip_usd = 20.0;
    cfg.max_order_usd = 50.0;
    cfg.first_leg_override = Some(LegRole::Hedge);
    cfg.leg2_liquidity_guard = Leg2LiquidityGuardConfig {
        enabled: true,
        min_coverage_ratio: 1.0,
        l1_only_min_coverage_ratio: 1.0,
        rth_open_blackout_ms: 300_000,
        jump_window_ms: 3_000,
        max_leg2_abs_move_bps: 15.0,
        ..Default::default()
    };

    let p = SimVenuePort::new(primary.clone(), 100.0)?;
    let h = SimVenuePort::new(hedge.clone(), 100.0)?;
    let mut c = PairBasisCoordinator::new(cfg.clone(), p.clone(), h.clone(), 200.0, 20_000, None)?;
    p.set_book(NormalizedLegBook::from_l1(
        t_open_7s,
        t_open_7s,
        Decimal::new(9995, 2),
        Decimal::from(5),
        Decimal::new(10000, 2),
        Decimal::from(5),
    )?);
    h.set_book(NormalizedLegBook::from_l1(
        t_open_7s,
        t_open_7s,
        Decimal::new(10020, 2),
        Decimal::from(5),
        Decimal::new(10025, 2),
        Decimal::from(5),
    )?);
    let out_blk = c
        .step_live(
            &VirtualClock::new(t_open_7s),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert_eq!(
        out_blk,
        PairStepOutcome::Hold {
            reason: "rth_open_blackout".to_owned()
        }
    );
    assert!(h.submitted_orders().is_empty());

    // After 09:35:00 ET blackout ends -> entry executes cleanly!
    p.set_book(NormalizedLegBook::from_l1(
        t_open_5m,
        t_open_5m,
        Decimal::new(9995, 2),
        Decimal::from(5),
        Decimal::new(10000, 2),
        Decimal::from(5),
    )?);
    h.set_book(NormalizedLegBook::from_l1(
        t_open_5m,
        t_open_5m,
        Decimal::new(10020, 2),
        Decimal::from(5),
        Decimal::new(10025, 2),
        Decimal::from(5),
    )?);
    let out_ok = c
        .step_live(
            &VirtualClock::new(t_open_5m),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert!(matches!(
        out_ok,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));

    // 2) Leg-2 Jump Velocity Guard: Primary (Arcus) jumps 25 bp in 1s while Hedge (XYZ) stays flat!
    let t_j0 = t_open_5m + 10_000;
    let t_j1 = t_j0 + 1_000;
    let p_j = SimVenuePort::new(primary.clone(), 100.0)?;
    let h_j = SimVenuePort::new(hedge.clone(), 100.0)?;
    let mut c_j =
        PairBasisCoordinator::new(cfg.clone(), p_j.clone(), h_j.clone(), 200.0, 20_000, None)?;
    // Tick 1: flat basis (no trade), records Leg-2 mid = 100.25
    p_j.set_book(NormalizedLegBook::from_l1(
        t_j0,
        t_j0,
        Decimal::new(10024, 2),
        Decimal::from(5),
        Decimal::new(10026, 2),
        Decimal::from(5),
    )?);
    h_j.set_book(NormalizedLegBook::from_l1(
        t_j0,
        t_j0,
        Decimal::new(10024, 2),
        Decimal::from(5),
        Decimal::new(10026, 2),
        Decimal::from(5),
    )?);
    let _ = c_j
        .step_live(
            &VirtualClock::new(t_j0),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    // Tick 2 (+1s): Leg-2 drops 25 bp to 100.00 while Hedge stays at 100.25 -> triggers entry signal,
    // MUST be blocked by `leg2_jump_velocity`!
    p_j.set_book(NormalizedLegBook::from_l1(
        t_j1,
        t_j1,
        Decimal::new(9999, 2),
        Decimal::from(5),
        Decimal::new(10001, 2),
        Decimal::from(5),
    )?);
    h_j.set_book(NormalizedLegBook::from_l1(
        t_j1,
        t_j1,
        Decimal::new(10024, 2),
        Decimal::from(5),
        Decimal::new(10026, 2),
        Decimal::from(5),
    )?);
    let out_jump = c_j
        .step_live(
            &VirtualClock::new(t_j1),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert_eq!(
        out_jump,
        PairStepOutcome::Hold {
            reason: "leg2_jump_velocity".to_owned()
        }
    );

    // 3) Risk-reducing EXIT during RTH open blackout + 25 bp Leg-2 jump MUST stay 100% exempt!
    let pos = Decimal::new(20, 2);
    let p_ex = SimVenuePort::new(primary.clone(), 100.0)?;
    let h_ex = SimVenuePort::new(hedge.clone(), 100.0)?;
    let mut c_ex = PairBasisCoordinator::new(cfg, p_ex.clone(), h_ex.clone(), 200.0, 20_000, None)?;
    c_ex.core
        .reconcile_positions(pos, -pos, t_open_7s - 500, t_open_7s - 500, t_open_7s - 500);
    p_ex.set_position(pos);
    h_ex.set_position(-pos);
    p_ex.set_book(NormalizedLegBook::from_l1(
        t_open_7s,
        t_open_7s,
        Decimal::new(10010, 2),
        Decimal::from(5),
        Decimal::new(10015, 2),
        Decimal::from(5),
    )?);
    h_ex.set_book(NormalizedLegBook::from_l1(
        t_open_7s,
        t_open_7s,
        Decimal::new(10000, 2),
        Decimal::from(5),
        Decimal::new(10005, 2),
        Decimal::from(5),
    )?);
    let out_ex = c_ex
        .step_live(
            &VirtualClock::new(t_open_7s),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert!(matches!(
        out_ex,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));

    // 4) NYSE holiday (Dec 25 09:31 ET) is NOT an RTH open blackout
    assert!(!crate::strategy::pair_basis::leg2_guard::is_in_rth_open_blackout(t_holiday, 300_000));
    Ok(())
}
