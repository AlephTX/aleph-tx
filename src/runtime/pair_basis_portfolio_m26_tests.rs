//! Milestone 26A Live & Shadow two-incumbent split-release rotation regression tests:
//! - Case 1 (Live 2-incumbent split-release conversion): cap $200 fully held by two $100
//!   incumbents (A & B) blocking a $150 challenger C -> `max_incumbents_per_rotation = 1` blocks;
//!   `max_incumbents_per_rotation = 2` unwinds BOTH A & B, promotes C, converts C with pro-rata
//!   captured notional (`total_captured == ~150`, zero double-counting) and exact conservation!
//! - Case 2 (Shadow 2-incumbent split-release conversion): read-only shadow virtual overlay
//!   releases both A & B and converts C cleanly with pro-rata attribution & exact conservation.
//! - Case 3 (Live 2nd-leg mid-sweep abort when challenger vanishes after leg 1 executes):
//!   after A unwinds, C's book collapses before B is stepped -> `is_second_leg_still_needed`
//!   aborts B so B stays open untouched and A's single rotation cleanly expires (`1/0/1`).

use super::*;
use crate::runtime::pair_basis_portfolio::types::RotationStepCtx;
use crate::strategy::pair_basis::EntryGateDecision;

#[tokio::test]
async fn m26_a_live_and_shadow_two_incumbent_split_release_and_second_leg_abort() {
    let t0 = 1_767_260_000_000_u64;
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 200.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };

    // Case 1 (Live) & Case 2 (Shadow): Fragmented $200 cap ($100 A + $100 B) blocking $150 C.
    for is_dry_run in [false, true] {
        let scope = OrderIdentityScope::portfolio(if is_dry_run {
            "m26_a_shadow_pair"
        } else {
            "m26_a_live_pair"
        });
        let clock = StepClock::new(t0);
        let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 0, is_dry_run);
        cfg_a.exit_bp = 4.0;
        let mut cfg_b = mk_cfg("xyz_b", "B", 100.0, 150.0, 10.0, 0, is_dry_run);
        cfg_b.exit_bp = 4.0;
        let mut cfg_c = mk_cfg("xyz_c", "C", 150.0, 200.0, 150.0, 0, is_dry_run);
        cfg_c.exit_bp = 2.0;
        cfg_c.primary.step_size = Decimal::new(1, 1);
        cfg_c.hedge.step_size = Decimal::new(1, 1);
        cfg_c.primary.min_order_size = Decimal::new(15, 1);
        cfg_c.hedge.min_order_size = Decimal::new(15, 1);
        cfg_c.primary.min_order_notional_usd = 140.0;
        cfg_c.hedge.min_order_notional_usd = 140.0;

        let (pa, ha) = (
            SimVenuePort::new(cfg_a.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_a.hedge.clone(), 1_000.0).unwrap(),
        );
        let (pb, hb) = (
            SimVenuePort::new(cfg_b.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_b.hedge.clone(), 1_000.0).unwrap(),
        );
        let (pc, hc) = (
            SimVenuePort::new(cfg_c.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_c.hedge.clone(), 1_000.0).unwrap(),
        );
        for port in [&pa, &ha, &pb, &hb, &pc, &hc] {
            port.set_fast_book_max_age_ms(Some(5_000));
        }
        let mut coords = vec![
            PairBasisCoordinator::new_for_portfolio(
                cfg_a,
                pa,
                ha,
                1_000.0,
                utc_day_from_ms(t0),
                None,
                scope,
            )
            .unwrap(),
            PairBasisCoordinator::new_for_portfolio(
                cfg_b,
                pb,
                hb,
                1_000.0,
                utc_day_from_ms(t0),
                None,
                scope,
            )
            .unwrap(),
            PairBasisCoordinator::new_for_portfolio(
                cfg_c,
                pc,
                hc,
                1_000.0,
                utc_day_from_ms(t0),
                None,
                scope,
            )
            .unwrap(),
        ];

        let tele = mk_telemetry(&coords, caps, t0);
        let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
        let pass = SlotPass::new(3);
        let retry = vec![0_u64; 3];
        let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
        let mut fx_b = vec![BTreeMap::new(); 3];
        let mut last_fx = vec![None; 3];
        let mut bud_b = vec![BTreeMap::new(); 3];
        let mut policy = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            cap_rotation: CapRotationConfig::default(),
            ..Default::default()
        };
        let mut rot_state = PortfolioRotationState::new(3);

        // Seed open balanced positions on A (+1.0, $100) and B (+1.0, $100).
        set_pair_books(&coords[0], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[2], t0, ("99.99", "100.01"), ("99.99", "100.01"));
        if is_dry_run {
            for i in [0, 1] {
                coords[i].primary_port().set_position(Decimal::ONE);
                coords[i].hedge_port().set_position(-Decimal::ONE);
                coords[i].reconcile_from_venues(t0).await.unwrap();
                coords[i]
                    .step_live_with_entry_gate(&clock, &mut fx, None, |_, _| {
                        EntryGateDecision::Allow
                    })
                    .await
                    .unwrap();
            }
        } else {
            step_portfolio_shadow_tick_with_rotation(
                &mut coords,
                &pass,
                &tele,
                &dl,
                caps,
                policy,
                &retry,
                &mut rot_state,
                &clock,
                &mut fx,
                &mut fx_b,
                &mut last_fx,
                &mut bud_b,
            )
            .await
            .unwrap();
        }
        assert!(coords[0].has_open_position());
        assert!(coords[1].has_open_position());
        assert!(!coords[2].has_open_position());

        // Intermediate refresh at t0 + 3_000 keeps open valuation windows fresh at t_rot = t0 + 6_000.
        clock.set(t0 + 3_000);
        set_pair_books(
            &coords[0],
            t0 + 3_000,
            ("99.98", "100.02"),
            ("99.98", "100.00"),
        );
        set_pair_books(
            &coords[1],
            t0 + 3_000,
            ("99.98", "100.02"),
            ("99.98", "100.00"),
        );
        set_pair_books(
            &coords[2],
            t0 + 3_000,
            ("99.99", "100.01"),
            ("99.99", "100.01"),
        );
        step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();

        // T_rot: A & B close at 0.0 bp (sac 4.0 bp each), C offers ~24 bp for $150 clip.
        let t_rot = t0 + 6_000;
        clock.set(t_rot);
        set_pair_books(&coords[0], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[2], t_rot, ("99.74", "99.76"), ("99.98", "100.00"));

        // With `max_incumbents_per_rotation = 1`, neither single incumbent unlocks $150 C.
        policy.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 30_000,
            force_ioc: true,
            max_incumbents_per_rotation: 1,
            ..Default::default()
        };
        assert!(
            rot_state
                .plan_tick_plan(&coords, &tele, &dl, caps, policy, &retry, t_rot, &mut fx)
                .is_none(),
            "single-incumbent mode must NOT unlock $150 C from fragmented $100+$100 cap"
        );

        // Enable `max_incumbents_per_rotation = 2` -> unwinds BOTH A & B, then converts C!
        policy.cap_rotation.max_incumbents_per_rotation = 2;
        let outs = step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();
        if !is_dry_run {
            assert!(!coords[0].has_open_position(), "A must unwind");
            assert!(!coords[1].has_open_position(), "B must unwind");
            assert!(coords[2].has_open_position(), "C must convert");
        } else {
            assert!(outs.iter().any(|(i, o)| *i == 2
                && matches!(
                    o,
                    PairStepOutcome::ShadowSignal {
                        action_kind: "enter_pair_ioc",
                        ..
                    }
                )));
        }

        let attr = rot_state
            .finalize_attribution(&coords)
            .expect("2-incumbent split-release must emit attribution");
        assert!(attr.conservation_invariants_hold());
        assert_eq!(attr.total_rotations, 2);
        assert_eq!(attr.total_challengers_filled, 2);
        assert_eq!(attr.total_priority_windows_expired, 0);
        assert_eq!(attr.pairs.len(), 2);
        assert!((attr.total_rotated_notional_usd - 200.0).abs() < 3.0);
        // Zero double-counting: total captured notional == ~150.0 (NOT 300.0)!
        assert!(
            (attr.total_captured_challenger_notional_usd - 150.0).abs() < 3.0,
            "pro-rata captured notional must be ~$150 (zero double-counting), got {}",
            attr.total_captured_challenger_notional_usd
        );
        assert!(
            attr.realized_net_rotation_gain_bps > 10.0,
            "realized net rotation gain should be strongly positive, got {}",
            attr.realized_net_rotation_gain_bps
        );
    }

    // Case 3: Live 2nd-leg abort both when challenger edge vanishes completely AND when
    // challenger edge decays to still-actionable 12 bp (~5 bp joint gain < 10 bp floor).
    for (floor, fresh_p, fresh_h) in [
        (5.0, ("99.99", "100.01"), ("99.99", "100.01")),
        (10.0, ("99.74", "99.76"), ("99.88", "99.90")),
    ] {
        let scope = OrderIdentityScope::portfolio("m26_a_live_abort_leg2");
        let clock = StepClock::new(t0);
        let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 0, false);
        cfg_a.exit_bp = 4.0;
        let mut cfg_b = mk_cfg("xyz_b", "B", 100.0, 150.0, 10.0, 0, false);
        cfg_b.exit_bp = 4.0;
        let mut cfg_c = mk_cfg("xyz_c", "C", 150.0, 200.0, 150.0, 0, false);
        cfg_c.exit_bp = 2.0;
        cfg_c.primary.step_size = Decimal::new(1, 1);
        cfg_c.hedge.step_size = Decimal::new(1, 1);
        cfg_c.primary.min_order_size = Decimal::new(15, 1);
        cfg_c.hedge.min_order_size = Decimal::new(15, 1);
        cfg_c.primary.min_order_notional_usd = 140.0;
        cfg_c.hedge.min_order_notional_usd = 140.0;

        let (pa, ha) = (
            SimVenuePort::new(cfg_a.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_a.hedge.clone(), 1_000.0).unwrap(),
        );
        let (pb, hb) = (
            SimVenuePort::new(cfg_b.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_b.hedge.clone(), 1_000.0).unwrap(),
        );
        let (pc, hc) = (
            SimVenuePort::new(cfg_c.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_c.hedge.clone(), 1_000.0).unwrap(),
        );
        for port in [&pa, &ha, &pb, &hb, &pc, &hc] {
            port.set_fast_book_max_age_ms(Some(5_000));
        }
        let mut coords = vec![
            PairBasisCoordinator::new_for_portfolio(
                cfg_a,
                pa,
                ha,
                1_000.0,
                utc_day_from_ms(t0),
                None,
                scope,
            )
            .unwrap(),
            PairBasisCoordinator::new_for_portfolio(
                cfg_b,
                pb,
                hb,
                1_000.0,
                utc_day_from_ms(t0),
                None,
                scope,
            )
            .unwrap(),
            PairBasisCoordinator::new_for_portfolio(
                cfg_c,
                pc,
                hc,
                1_000.0,
                utc_day_from_ms(t0),
                None,
                scope,
            )
            .unwrap(),
        ];
        let tele = mk_telemetry(&coords, caps, t0);
        let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
        let pass = SlotPass::new(3);
        let retry = vec![0_u64; 3];
        let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
        let mut fx_b = vec![BTreeMap::new(); 3];
        let mut last_fx = vec![None; 3];
        let mut bud_b = vec![BTreeMap::new(); 3];
        let mut policy = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            cap_rotation: CapRotationConfig::default(),
            ..Default::default()
        };
        let mut rot_state = PortfolioRotationState::new(3);

        set_pair_books(&coords[0], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[2], t0, ("99.99", "100.01"), ("99.99", "100.01"));
        step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();

        clock.set(t0 + 3_000);
        set_pair_books(
            &coords[0],
            t0 + 3_000,
            ("99.98", "100.02"),
            ("99.98", "100.00"),
        );
        set_pair_books(
            &coords[1],
            t0 + 3_000,
            ("99.98", "100.02"),
            ("99.98", "100.00"),
        );
        set_pair_books(
            &coords[2],
            t0 + 3_000,
            ("99.99", "100.01"),
            ("99.99", "100.01"),
        );
        step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();

        let t_rot = t0 + 6_000;
        clock.set(t_rot);
        set_pair_books(&coords[0], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[2], t_rot, ("99.74", "99.76"), ("99.98", "100.00"));
        policy.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: floor,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 30_000,
            force_ioc: true,
            max_incumbents_per_rotation: 2,
            ..Default::default()
        };

        let mut rot_plan = rot_state.plan_tick_plan_with_overlay(
            &coords, &tele, &dl, caps, policy, &retry, None, t_rot, &mut fx,
        );
        assert!(rot_plan.as_ref().is_some_and(|p| p.legs.len() == 2));
        let rot_ctx = RotationStepCtx {
            telemetry: &tele,
            daily_loss: &dl,
            external_daily_loss: None,
            caps,
            policy,
            slot_retry_after_ms: &retry,
            virtual_overlay: None,
        };
        let mut dirty = false;

        // Step leg 1 (slot 0 = A) -> executes rotation unwind!
        let _ = rot_ctx
            .step_slot_with_rotation(
                0,
                &[0, 1, 2],
                &mut dirty,
                &mut rot_plan,
                &mut coords,
                &mut rot_state,
                &clock,
                None,
                &mut fx,
                |_, _| EntryGateDecision::Allow,
            )
            .await
            .unwrap();
        assert!(!coords[0].has_open_position(), "leg 1 (A) must unwind");
        assert!(
            rot_plan
                .as_ref()
                .is_some_and(|p| p.first_leg_fired && p.legs.len() == 1),
            "remaining plan must hold leg 2 with first_leg_fired=true"
        );

        // Challenger C's edge weakens/vanishes while leg 1's RPC was running!
        set_pair_books(&coords[2], t_rot, fresh_p, fresh_h);
        let released = VirtualSweepOverlay {
            agg_one_side_usd: -coords[1].open_notional_usd(),
            ..Default::default()
        };
        let mut actionable = |overlay| {
            rot_state.is_challenger_actionable_now(
                2, &coords, &tele, &dl, caps, policy, &retry, overlay, t_rot, &mut fx,
            )
        };
        assert!(!actionable(None));
        assert_eq!(actionable(Some(released)), floor == 10.0);
        dirty = true;

        // Step leg 2 (slot 1 = B) -> MUST abort leg 2 and leave B open untouched!
        let _ = rot_ctx
            .step_slot_with_rotation(
                1,
                &[1, 2],
                &mut dirty,
                &mut rot_plan,
                &mut coords,
                &mut rot_state,
                &clock,
                None,
                &mut fx,
                |_, _| EntryGateDecision::Allow,
            )
            .await
            .unwrap();
        assert!(
            coords[1].has_open_position(),
            "leg 2 (B) MUST remain open when fresh challenger edge cannot fund pair hurdle (floor={floor})"
        );
        assert!(rot_plan.is_none());

        // Step C -> without both releases (or vanished edge), leg 1's capture expires cleanly (`1/0/1`).
        let out_c = rot_ctx
            .step_slot_with_rotation(
                2,
                &[2],
                &mut dirty,
                &mut rot_plan,
                &mut coords,
                &mut rot_state,
                &clock,
                None,
                &mut fx,
                |_, _| {
                    if floor == 10.0 {
                        EntryGateDecision::Block("portfolio_notional_cap")
                    } else {
                        EntryGateDecision::Allow
                    }
                },
            )
            .await
            .unwrap();
        rot_state.on_slot_stepped(2, &coords, Some(&out_c), false, t_rot);
        let attr = rot_state.finalize_attribution(&coords).unwrap();
        assert!(attr.conservation_invariants_hold());
        assert_eq!(attr.total_rotations, 1);
        assert_eq!(attr.total_challengers_filled, 0);
        assert_eq!(attr.total_priority_windows_expired, 1);
        assert_eq!(attr.total_captured_challenger_notional_usd, 0.0);
        assert!(attr.realized_net_rotation_gain_bps < 0.0);
    }

    // Case 4 (Carbon R3 P1-1): Small sub-surplus micro-tick during Leg 1's async RPC
    // (24 bp -> 22 bp on min_net_gain = 5 bp) MUST NOT falsely abort Leg 2; instead Leg 2
    // executes cleanly and Challenger C converts (`2 / 2 / 0`).
    {
        let scope = OrderIdentityScope::portfolio("m26_r4_live_microtick_tighten");
        let clock = StepClock::new(t0);
        let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 0, false);
        cfg_a.exit_bp = 4.0;
        let mut cfg_b = mk_cfg("xyz_b", "B", 100.0, 150.0, 10.0, 0, false);
        cfg_b.exit_bp = 4.0;
        let mut cfg_c = mk_cfg("xyz_c", "C", 150.0, 200.0, 140.0, 0, false);
        cfg_c.exit_bp = 2.0;
        cfg_c.primary.min_order_size = Decimal::new(15, 1);
        cfg_c.hedge.min_order_size = Decimal::new(15, 1);
        let mut coords: Vec<_> = [cfg_a, cfg_b, cfg_c]
            .into_iter()
            .map(|c| {
                let p = SimVenuePort::new(c.primary.clone(), 1_000.0).unwrap();
                let h = SimVenuePort::new(c.hedge.clone(), 1_000.0).unwrap();
                p.set_fast_book_max_age_ms(Some(5_000));
                h.set_fast_book_max_age_ms(Some(5_000));
                PairBasisCoordinator::new_for_portfolio(
                    c,
                    p,
                    h,
                    1_000.0,
                    utc_day_from_ms(t0),
                    None,
                    scope,
                )
                .unwrap()
            })
            .collect();
        let tele = mk_telemetry(&coords, caps, t0);
        let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
        let pass = SlotPass::new(3);
        let retry = vec![0_u64; 3];
        let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
        let mut fx_b = vec![BTreeMap::new(); 3];
        let mut last_fx = vec![None; 3];
        let mut bud_b = vec![BTreeMap::new(); 3];
        let mut policy = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            cap_rotation: CapRotationConfig::default(),
            ..Default::default()
        };
        let mut rot_state = PortfolioRotationState::new(3);
        set_pair_books(&coords[0], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[2], t0, ("99.99", "100.01"), ("99.99", "100.01"));
        step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();
        let t_mid = t0 + 3_000;
        clock.set(t_mid);
        set_pair_books(&coords[0], t_mid, ("99.99", "100.01"), ("99.99", "100.01"));
        set_pair_books(&coords[1], t_mid, ("99.99", "100.01"), ("99.99", "100.01"));
        set_pair_books(&coords[2], t_mid, ("99.99", "100.01"), ("99.99", "100.01"));
        step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();

        let t_rot = t0 + 6_000;
        clock.set(t_rot);
        set_pair_books(&coords[0], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[2], t_rot, ("99.74", "99.76"), ("99.98", "100.00"));
        policy.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 30_000,
            force_ioc: true,
            max_incumbents_per_rotation: 2,
            ..Default::default()
        };
        let mut rot_plan = rot_state.plan_tick_plan_with_overlay(
            &coords, &tele, &dl, caps, policy, &retry, None, t_rot, &mut fx,
        );
        let rot_ctx = RotationStepCtx {
            telemetry: &tele,
            daily_loss: &dl,
            external_daily_loss: None,
            caps,
            policy,
            slot_retry_after_ms: &retry,
            virtual_overlay: None,
        };
        let mut dirty = false;
        let _ = rot_ctx
            .step_slot_with_rotation(
                0,
                &[0, 1, 2],
                &mut dirty,
                &mut rot_plan,
                &mut coords,
                &mut rot_state,
                &clock,
                None,
                &mut fx,
                |_, _| EntryGateDecision::Allow,
            )
            .await
            .unwrap();
        assert!(!coords[0].has_open_position());
        // Challenger C ticks slightly down by ~2 bp (still ~22 bp >> 5 bp floor).
        set_pair_books(&coords[2], t_rot, ("99.74", "99.76"), ("99.96", "99.98"));
        dirty = true;
        let _ = rot_ctx
            .step_slot_with_rotation(
                1,
                &[1, 2],
                &mut dirty,
                &mut rot_plan,
                &mut coords,
                &mut rot_state,
                &clock,
                None,
                &mut fx,
                |_, _| EntryGateDecision::Allow,
            )
            .await
            .unwrap();
        assert!(
            !coords[1].has_open_position(),
            "sub-surplus micro-tick MUST NOT falsely abort Leg 2"
        );
        let out_c = rot_ctx
            .step_slot_with_rotation(
                2,
                &[2],
                &mut dirty,
                &mut rot_plan,
                &mut coords,
                &mut rot_state,
                &clock,
                None,
                &mut fx,
                |_, _| EntryGateDecision::Allow,
            )
            .await
            .unwrap();
        rot_state.on_slot_stepped(2, &coords, Some(&out_c), false, t_rot);
        assert!(coords[2].has_open_position());
        let attr = rot_state.finalize_attribution(&coords).unwrap();
        assert!(attr.conservation_invariants_hold());
        assert_eq!(attr.total_rotations, 2);
        assert_eq!(attr.total_challengers_filled, 2);
        assert_eq!(attr.total_priority_windows_expired, 0);
    }
}

#[path = "pair_basis_portfolio_m26_r2_tests.rs"]
mod r2;
