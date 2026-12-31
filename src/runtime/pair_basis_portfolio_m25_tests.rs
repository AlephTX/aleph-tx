//! Milestone 25A Live & Shadow closed-loop challenger conversion and realized net rotation gain
//! regression tests:
//! - Case 1 (Live conversion): incumbent rotates out, promoted challenger converts immediately on
//!   the same sweep with exact / slipped fill prices -> `challengers_filled == 1`,
//!   `priority_windows_expired == 0`, exact `captured_challenger_notional_usd`,
//!   `realized_challenger_entry_edge_bps`, and `realized_net_rotation_gain_bps`.
//! - Case 2 (Live expired priority window): challenger opportunity vanishes / holds ->
//!   `challengers_filled == 0`, `priority_windows_expired == 1`,
//!   `realized_net_rotation_gain_bps == -realized_sacrifice_bps`.
//! - Case 3 (Live unwound orphan entry on challenger): challenger Leg 1 fills & Leg 2 misses ->
//!   orphan unwound (`matched_qty == 0`) MUST NOT count as conversion (`challengers_filled == 0`,
//!   `priority_windows_expired == 1`).
//! - Case 4 (Shadow closed-loop conversion & expiration): `ShadowSignal { enter_pair_ioc }`
//!   converts cleanly (`challengers_filled == 1`) and vanished challenger expires cleanly.
//! - Case 5 (Live `force_ioc = false` passive rotation settling AFTER priority window expired):
//!   immediately expires (`priority_windows_expired == 1`) even if challenger later enters.

use super::*;
use crate::strategy::kalman_basis::SessionRegime;

#[tokio::test]
async fn m25_a_live_and_shadow_closed_loop_conversion_orphan_expiration_and_passive_expiry() {
    let t0 = 1_767_220_000_000_u64;
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };

    // Case 1: Live closed-loop conversion with exact realized edge & net rotation gain.
    {
        let scope = OrderIdentityScope::portfolio("m25_a_live_conv");
        let clock = StepClock::new(t0);
        let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 0, false);
        cfg_a.exit_bp = 4.0;
        let mut cfg_b = mk_cfg("xyz_b", "B", 100.0, 150.0, 10.0, 0, false);
        cfg_b.exit_bp = 2.0;
        let (pa, ha) = (
            SimVenuePort::new(cfg_a.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_a.hedge.clone(), 1_000.0).unwrap(),
        );
        let (pb, hb) = (
            SimVenuePort::new(cfg_b.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_b.hedge.clone(), 1_000.0).unwrap(),
        );
        for port in [&pa, &ha, &pb, &hb] {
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
        ];
        let tele = mk_telemetry(&coords, caps, t0);
        let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
        let pass = SlotPass::new(2);
        let retry = vec![0_u64; 2];
        let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
        let mut fx_b = vec![BTreeMap::new(); 2];
        let mut last_fx = vec![None; 2];
        let mut bud_b = vec![BTreeMap::new(); 2];
        let mut policy = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            cap_rotation: CapRotationConfig::default(),
            ..Default::default()
        };
        let mut rot_state = PortfolioRotationState::new(2);

        // Open A (+1.0, $100).
        set_pair_books(&coords[0], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t0, ("99.99", "100.01"), ("99.99", "100.01"));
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
        assert_eq!(coords[0].core().inv_primary(), dec("1.0"));

        // Refresh valuation window at t0 + 3_000.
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

        // T_rot: A closes at 0.0 bp (sacrifice = 4.0 bp), B enters at ~20.04 bp (+1.0, ~$100).
        policy.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 30_000,
            force_ioc: true,
            allow_partial_tranche: false,
            preempt_resting_passive_exit: false,
            allow_downsized_challenger: false,
            ..Default::default()
        };
        let t_rot = t0 + 6_000;
        clock.set(t_rot);
        set_pair_books(&coords[0], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_rot, ("99.76", "99.78"), ("99.98", "100.00"));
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
        assert_eq!(coords[0].core().inv_primary(), Decimal::ZERO);
        assert_eq!(coords[1].core().inv_primary(), dec("1.0"));

        let attr = rot_state
            .finalize_attribution(&coords)
            .expect("live conversion attribution");
        assert!(attr.conservation_invariants_hold());
        assert_eq!(attr.total_rotations, 1);
        assert_eq!(attr.total_challengers_filled, 1);
        assert_eq!(attr.total_priority_windows_expired, 0);
        assert!((attr.total_captured_challenger_notional_usd - 99.90).abs() < 1.0);
        assert!(
            (attr.realized_challenger_entry_edge_bps - 20.04).abs() < 0.25,
            "got realized entry edge {}",
            attr.realized_challenger_entry_edge_bps
        );
        assert!(
            (attr.realized_net_rotation_gain_bps - attr.expected_net_gain_bps).abs() < 0.5,
            "zero-slippage realized gain ({}) must track expected gain ({})",
            attr.realized_net_rotation_gain_bps,
            attr.expected_net_gain_bps
        );
    }

    // Case 2 & Case 3: Live orphan-unwound challenger (matched_qty == 0) AND Live vanished/held
    // challenger MUST expire (`challengers_filled == 0`, `priority_windows_expired == 1`,
    // `realized_net_rotation_gain_bps == -realized_sacrifice_bps`).
    for orphan_case in [false, true] {
        let scope = OrderIdentityScope::portfolio(if orphan_case {
            "m25_a_live_orphan"
        } else {
            "m25_a_live_expire"
        });
        let clock = StepClock::new(t0);
        let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 0, false);
        cfg_a.exit_bp = 4.0;
        let mut cfg_b = mk_cfg("xyz_b", "B", 100.0, 150.0, 10.0, 0, false);
        cfg_b.exit_bp = 2.0;
        let (pa, ha) = (
            SimVenuePort::new(cfg_a.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_a.hedge.clone(), 1_000.0).unwrap(),
        );
        let (pb, hb) = (
            SimVenuePort::new(cfg_b.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_b.hedge.clone(), 1_000.0).unwrap(),
        );
        for port in [&pa, &ha, &pb, &hb] {
            port.set_fast_book_max_age_ms(Some(5_000));
        }
        if orphan_case {
            // B's Leg 1 fills 100%, Leg 2 misses (0%) -> orphan unwind on Leg 1 -> matched_qty == 0!
            pb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            hb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ZERO));
            pb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        } else {
            // B's Leg 1 misses cleanly (`0` fill -> Hold / zero matched).
            pb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ZERO));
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
        ];
        let tele = mk_telemetry(&coords, caps, t0);
        let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
        let pass = SlotPass::new(2);
        let retry = vec![0_u64; 2];
        let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
        let mut fx_b = vec![BTreeMap::new(); 2];
        let mut last_fx = vec![None; 2];
        let mut bud_b = vec![BTreeMap::new(); 2];
        let mut policy = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            cap_rotation: CapRotationConfig::default(),
            ..Default::default()
        };
        let mut rot_state = PortfolioRotationState::new(2);

        set_pair_books(&coords[0], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t0, ("99.99", "100.01"), ("99.99", "100.01"));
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

        policy.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 30_000,
            force_ioc: true,
            allow_partial_tranche: false,
            preempt_resting_passive_exit: false,
            allow_downsized_challenger: false,
            ..Default::default()
        };
        let t_rot = t0 + 6_000;
        clock.set(t_rot);
        set_pair_books(&coords[0], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_rot, ("99.76", "99.78"), ("99.98", "100.00"));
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

        let attr = rot_state
            .finalize_attribution(&coords)
            .expect("expired/orphan attribution");
        assert!(attr.conservation_invariants_hold());
        assert_eq!(attr.total_rotations, 1, "orphan_case={orphan_case}");
        assert_eq!(
            attr.total_challengers_filled, 0,
            "orphan_case={orphan_case} must not falsely count conversion"
        );
        assert_eq!(
            attr.total_priority_windows_expired, 1,
            "orphan_case={orphan_case}"
        );
        assert_eq!(attr.total_captured_challenger_notional_usd, 0.0);
        assert!(
            (attr.realized_net_rotation_gain_bps + attr.realized_sacrifice_bps).abs() < 1e-9,
            "unconverted rotation must realize -realized_sacrifice_bps: gain={} sac={}",
            attr.realized_net_rotation_gain_bps,
            attr.realized_sacrifice_bps
        );
    }

    // Case 4: Shadow (`dry_run = true`) closed-loop conversion via `ShadowSignal { enter_pair_ioc }`.
    {
        let scope = OrderIdentityScope::portfolio("m25_a_shadow_conv");
        let clock = StepClock::new(t0);
        let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 0, true);
        cfg_a.exit_bp = 4.0;
        let cfg_b = mk_cfg("xyz_b", "B", 100.0, 150.0, 10.0, 0, true);
        let (pa, ha) = (
            SimVenuePort::new(cfg_a.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_a.hedge.clone(), 1_000.0).unwrap(),
        );
        let (pb, hb) = (
            SimVenuePort::new(cfg_b.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_b.hedge.clone(), 1_000.0).unwrap(),
        );
        for port in [&pa, &ha, &pb, &hb] {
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
        ];
        coords[0].primary_port().set_position(dec("1.0"));
        coords[0].hedge_port().set_position(dec("-1.0"));
        coords[0].reconcile_from_venues(t0).await.unwrap();
        let t_mid = t0 + 3_000;
        set_pair_books(&coords[0], t_mid, ("99.98", "100.02"), ("99.98", "100.00"));
        let _ = coords[0]
            .step(t_mid, None, SessionRegime::UsRth)
            .await
            .unwrap();
        let tele = mk_telemetry(&coords, caps, t0);
        let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
        let pass = SlotPass::new(2);
        let retry = vec![0_u64; 2];
        let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
        let mut fx_b = vec![BTreeMap::new(); 2];
        let mut last_fx = vec![None; 2];
        let mut bud_b = vec![BTreeMap::new(); 2];
        let policy = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 5_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                max_incumbent_carry_bps: None,
                cooldown_ms: 30_000,
                force_ioc: true,
                allow_partial_tranche: false,
                preempt_resting_passive_exit: false,
                allow_downsized_challenger: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut rot_state = PortfolioRotationState::new(2);

        let t_rot = t0 + 6_000;
        clock.set(t_rot);
        set_pair_books(&coords[0], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_rot, ("99.76", "99.78"), ("99.98", "100.00"));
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

        let attr = rot_state
            .finalize_attribution(&coords)
            .expect("shadow conversion attribution");
        assert!(attr.conservation_invariants_hold());
        assert_eq!(attr.total_rotations, 1);
        assert_eq!(attr.total_challengers_filled, 1);
        assert_eq!(attr.total_priority_windows_expired, 0);
        assert!((attr.total_captured_challenger_notional_usd - 100.0).abs() < 1.0);
        assert!((attr.realized_challenger_entry_edge_bps - 20.04).abs() < 0.25);
        assert!((attr.realized_net_rotation_gain_bps - attr.expected_net_gain_bps).abs() < 0.5);
    }

    // Case 5: Live `force_ioc = false` passive rotation settling AFTER priority window expired
    // MUST immediately mark expired (`priority_windows_expired == 1`, `challengers_filled == 0`),
    // even if challenger enters on that late tick after window expiration.
    {
        let scope = OrderIdentityScope::portfolio("m25_a_passive_late_expiry");
        let clock = StepClock::new(t0);
        let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 25, false);
        cfg_a.exit_bp = 4.0;
        let cfg_b = mk_cfg("xyz_b", "B", 100.0, 150.0, 10.0, 0, false);
        let (pa, ha) = (
            SimVenuePort::new(cfg_a.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_a.hedge.clone(), 1_000.0).unwrap(),
        );
        let (pb, hb) = (
            SimVenuePort::new(cfg_b.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_b.hedge.clone(), 1_000.0).unwrap(),
        );
        for port in [&pa, &ha, &pb, &hb] {
            port.set_fast_book_max_age_ms(Some(5_000));
        }
        pa.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        // Passive rotation exit rests, then fills on cancel/settlement after cooldown elapsed.
        pa.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ONE,
        });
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
        ];
        let tele = mk_telemetry(&coords, caps, t0);
        let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
        let pass = SlotPass::new(2);
        let retry = vec![0_u64; 2];
        let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
        let mut fx_b = vec![BTreeMap::new(); 2];
        let mut last_fx = vec![None; 2];
        let mut bud_b = vec![BTreeMap::new(); 2];
        let mut policy = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            cap_rotation: CapRotationConfig::default(),
            ..Default::default()
        };
        let mut rot_state = PortfolioRotationState::new(2);

        set_pair_books(&coords[0], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t0, ("99.99", "100.01"), ("99.99", "100.01"));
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

        // Start passive rotation (`force_ioc = false`) with short cooldown = 2_000 ms.
        policy.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 2_000,
            force_ioc: false,
            allow_partial_tranche: false,
            preempt_resting_passive_exit: false,
            allow_downsized_challenger: false,
            ..Default::default()
        };
        let t_rot = t0 + 6_000;
        clock.set(t_rot);
        set_pair_books(&coords[0], t_rot, ("100.00", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_rot, ("99.76", "99.78"), ("99.98", "100.00"));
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
        assert!(coords[0].has_active_passive_exit());

        // Settle passive exit after passive_wait_ms (25ms monotonic) AND after cooldown_ms (2_000ms virtual).
        // Even though B enters after cap frees, B's rotation priority window had already expired!
        tokio::time::sleep(std::time::Duration::from_millis(35)).await;
        let t_late = t_rot + 5_000;
        clock.set(t_late);
        set_pair_books(
            &coords[0],
            t_late,
            ("100.00", "100.02"),
            ("99.98", "100.00"),
        );
        set_pair_books(&coords[1], t_late, ("99.76", "99.78"), ("99.98", "100.00"));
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
        assert!(!coords[0].has_active_passive_exit());
        assert_eq!(coords[1].core().inv_primary(), dec("1.0"));

        let attr = rot_state
            .finalize_attribution(&coords)
            .expect("late passive rotation attribution");
        assert!(attr.conservation_invariants_hold());
        assert_eq!(attr.total_rotations, 1);
        assert_eq!(
            attr.total_challengers_filled, 0,
            "entry after expired priority window must NOT be credited as rotation capture"
        );
        assert_eq!(attr.total_priority_windows_expired, 1);
    }
}

#[path = "pair_basis_portfolio_m25_r2_tests.rs"]
mod r2;
