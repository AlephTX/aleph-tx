//! Milestone 26 Round 2 Live & Shadow regression tests closing Orbit Carbon High Round 1:
//! - `[P1-1]` Shared per-venue leverage cap 2-incumbent split-release (non-binding portfolio cap)
//!   executes both Leg 1 and Leg 2 and converts Challenger C cleanly without mid-sweep abort.
//! - `[P1-2]` Live passive 2-incumbent rotation (`force_ioc: false, max_incumbents_per_rotation: 2`)
//!   preserves both passive legs across async wall-clock elapsed time (`+5ms`), feeds Leg 1's
//!   pending passive release into Leg 2 revalidation, keeps Leg 1's capture alive while Leg 2 is
//!   still resting, and converts Challenger C (`2/2/0`, pro-rata zero double-counting).
//! - `[P1-3]` Resumed passes exclude spent partners from both initial and dirty rotation plans,
//!   retaining the one retry and mandatory supervision of resting exits and residuals.

use super::super::*;
use crate::runtime::pair_basis_portfolio::types::RotationStepCtx;
use crate::strategy::pair_basis::EntryGateDecision;

#[tokio::test]
async fn m26_r2_live_venue_cap_split_passive_pair_and_allowed_incumbent_refresh() {
    let t0 = 1_767_270_000_000_u64;

    // [P1-1] Shared per-venue leverage cap ($200 on TradeXyz via 0.10x on $2_000 equity;
    // portfolio_max_notional_usd = $1_000 non-binding) held by A ($100) + B ($100) blocking C ($150):
    // Both Leg 1 and Leg 2 must fire (no mid-sweep abort on venue-cap block) and C must convert!
    {
        let caps = PortfolioRiskCaps {
            portfolio_max_notional_usd: 1_000.0,
            max_venue_margin_util: 0.90,
            max_venue_leverage: 0.10,
        };
        let scope = OrderIdentityScope::portfolio("m26_r2_p1_1_venue_cap_pair");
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
        clock.set(t0 + 3_000);
        for (i, p) in [
            (0, ("99.98", "100.02")),
            (1, ("99.98", "100.02")),
            (2, ("99.99", "100.01")),
        ] {
            set_pair_books(&coords[i], t0 + 3_000, p, ("99.98", "100.00"));
        }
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

        // [P1-3] First checkpoint gives A one more turn behind B. A second interruption
        // spends that turn. B can no longer release enough to admit C without A.
        let mut resumed = SlotPass::new(3);
        resumed.visit(0);
        resumed.defer_once(0);
        let retry_order = resumed.order(&coords, t_rot, &mut fx);
        assert_eq!(retry_order, [1, 0, 2]);
        let mut prior_plan = rot_state.plan_tick_plan_with_overlay_and_allowed(
            &coords,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            None,
            Some(&retry_order),
            t_rot,
            &mut fx,
        );
        assert!(prior_plan.as_ref().is_some_and(|p| p.is_pair()));
        resumed.visit(0);
        resumed.defer_once(0);
        let remaining = resumed.order(&coords, t_rot, &mut fx);
        assert_eq!(remaining, [1, 2]);
        assert!(
            rot_state
                .plan_tick_plan_with_overlay_and_allowed(
                    &coords,
                    &tele,
                    &dl,
                    caps,
                    policy,
                    &retry,
                    None,
                    Some(&remaining),
                    t_rot,
                    &mut fx,
                )
                .is_none(),
            "a resumed pass must not initially pair B with spent A"
        );
        let mut dirty = true;
        RotationStepCtx {
            telemetry: &tele,
            daily_loss: &dl,
            external_daily_loss: Some(&dl),
            caps,
            policy,
            slot_retry_after_ms: &retry,
            virtual_overlay: None,
        }
        .refresh_plan_if_dirty(
            remaining[0],
            &remaining,
            &mut dirty,
            &mut prior_plan,
            &coords,
            &rot_state,
            t_rot,
            &mut fx,
        );
        assert!(
            !dirty && prior_plan.is_none(),
            "dirty replan revived spent A"
        );
        resumed.reset();
        assert_eq!(resumed.order(&coords, t_rot, &mut fx), [0, 1, 2]);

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
        assert!(!coords[0].has_open_position());
        assert!(!coords[1].has_open_position());
        assert!(coords[2].has_open_position());
        let attr = rot_state.finalize_attribution(&coords).unwrap();
        assert!(attr.conservation_invariants_hold());
        assert_eq!(attr.total_rotations, 2);
        assert_eq!(attr.total_challengers_filled, 2);
        assert_eq!(attr.total_priority_windows_expired, 0);
        assert!((attr.total_captured_challenger_notional_usd - 150.0).abs() < 3.0);

        // A reconciliation can reveal a residual even after C has used its turn.
        resumed.visit(2);
        coords[2].hedge_port().set_position(Decimal::ZERO);
        coords[2].reconcile_from_venues(t_rot + 5).await.unwrap();
        assert!(coords[2].confirmed_unplanned_residual_since_ms().is_some());
        assert_eq!(resumed.order(&coords, t_rot + 5, &mut fx)[0], 2);
    }

    // [P1-2] Live passive 2-incumbent rotation (`force_ioc: false, max_incumbents_per_rotation: 2`):
    // Leg 1 & Leg 2 post resting passive exits with >= 5ms async wall-clock gap; Leg 1 fills first
    // while Leg 2 is still resting (C steps blocked without prematurely expiring Leg 1's capture);
    // Leg 2 fills next and C converts with 2/2/0 and zero double-counting!
    {
        let caps = PortfolioRiskCaps {
            portfolio_max_notional_usd: 200.0,
            max_venue_margin_util: 0.90,
            max_venue_leverage: 10.0,
        };
        let scope = OrderIdentityScope::portfolio("m26_r2_p1_2_passive_pair");
        let clock = StepClock::new(t0);
        let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 20, false);
        cfg_a.exit_bp = 4.0;
        let mut cfg_b = mk_cfg("xyz_b", "B", 100.0, 150.0, 10.0, 20, false);
        cfg_b.exit_bp = 4.0;
        let mut cfg_c = mk_cfg("xyz_c", "C", 150.0, 200.0, 140.0, 0, false);
        cfg_c.exit_bp = 2.0;
        cfg_c.primary.min_order_size = Decimal::new(15, 1);
        cfg_c.hedge.min_order_size = Decimal::new(15, 1);
        let mut coords: Vec<_> = [cfg_a, cfg_b, cfg_c]
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let p = SimVenuePort::new(c.primary.clone(), 1_000.0).unwrap();
                let h = SimVenuePort::new(c.hedge.clone(), 1_000.0).unwrap();
                p.set_fast_book_max_age_ms(Some(5_000));
                h.set_fast_book_max_age_ms(Some(5_000));
                if i < 2 {
                    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
                    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
                        fill_on_cancel_ratio: Decimal::ONE,
                    });
                }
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
        clock.set(t0 + 3_000);
        for (i, p) in [
            (0, ("99.98", "100.02")),
            (1, ("99.98", "100.02")),
            (2, ("99.99", "100.01")),
        ] {
            set_pair_books(&coords[i], t0 + 3_000, p, ("99.98", "100.00"));
        }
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
            force_ioc: false,
            max_incumbents_per_rotation: 2,
            ..Default::default()
        };
        let mut rot_plan =
            rot_state.plan_tick_plan(&coords, &tele, &dl, caps, policy, &retry, t_rot, &mut fx);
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

        // Leg 1 posts resting passive exit at t_rot.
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
        assert!(coords[0].has_active_passive_exit());
        assert!(
            rot_plan
                .as_ref()
                .is_some_and(|p| p.first_leg_fired && p.legs.len() == 1)
        );

        // Wall-clock advances +5ms before Leg 2 posts its passive exit!
        clock.set(t_rot + 5);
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
            coords[1].has_active_passive_exit(),
            "Leg 2 must see Leg 1 pending passive release and post its own passive exit"
        );
        assert!(rot_plan.is_none());

        let mut resumed = SlotPass::new(3);
        resumed.visit(0);
        resumed.visit(2);
        let supervised = resumed.order(&coords, t_rot + 5, &mut fx);
        assert_eq!(supervised.len(), 2);
        assert!(supervised.contains(&0) && supervised.contains(&1));

        // Wait past passive_wait_ms (20ms) so resting passive orders time out & IOC-unwind.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let t_settle1 = t_rot + 100;
        clock.set(t_settle1);
        set_pair_books(
            &coords[0],
            t_settle1,
            ("100.00", "100.02"),
            ("99.98", "100.00"),
        );
        set_pair_books(
            &coords[1],
            t_settle1,
            ("100.00", "100.02"),
            ("99.98", "100.00"),
        );
        set_pair_books(
            &coords[2],
            t_settle1,
            ("99.74", "99.76"),
            ("99.98", "100.00"),
        );

        // Settle Leg 1 ONLY first while Leg 2 is STILL resting; step C (still blocked)!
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
        assert!(!coords[0].has_open_position(), "Leg 1 must have settled");
        assert!(coords[1].has_active_passive_exit(), "Leg 2 still resting");
        // C steps while blocked by Leg 2 -> MUST NOT prematurely expire Leg 1's capture!
        let hold_c = PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".into(),
        };
        rot_state.on_slot_stepped(2, &coords, Some(&hold_c), false, t_settle1);
        assert_eq!(rot_state.active_challenger(t_settle1), Some(2));

        // Now settle Leg 2 -> BOTH captures survive and C converts!
        let t_settle2 = t_rot + 150;
        clock.set(t_settle2);
        set_pair_books(
            &coords[1],
            t_settle2,
            ("100.00", "100.02"),
            ("99.98", "100.00"),
        );
        set_pair_books(
            &coords[2],
            t_settle2,
            ("99.74", "99.76"),
            ("99.98", "100.00"),
        );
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
        assert!(!coords[1].has_open_position(), "Leg 2 must have settled");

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
        rot_state.on_slot_stepped(2, &coords, Some(&out_c), false, t_settle2);
        assert!(
            coords[2].has_open_position(),
            "C must convert after both passive legs settle"
        );

        let attr = rot_state.finalize_attribution(&coords).unwrap();
        assert!(attr.conservation_invariants_hold());
        assert_eq!(attr.total_rotations, 2);
        assert_eq!(attr.total_challengers_filled, 2);
        assert_eq!(attr.total_priority_windows_expired, 0);
        assert!((attr.total_captured_challenger_notional_usd - 150.0).abs() < 3.0);
    }
}
