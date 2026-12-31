//! Milestone 24 Round 2 live regression tests closing Orbit Carbon High Round 8 `[P1-2]`:
//! - Case A: `force_ioc = false` passive cap-rotation exit canceled with `0` fill by imminent
//!   funding preemption and replaced in the same `step_sampled` call by an imminent-funding IOC
//!   exit MUST NOT fabricate a completed cap rotation in `rotation_attribution`.
//! - Case B: Multi-poll `pending_passive_preempt` settling with a maker fill-on-cancel while the
//!   challenger vanished (`0 bp`) MUST NOT arm `cooldown_ms` or promote the vanished challenger.

use super::*;
use crate::runtime::venue_port::VenueLegFundingSample;
use crate::strategy::basis_funding_ranking::ImminentFundingExitConfig;

#[tokio::test]
async fn m24_r2_p1_2_live_passive_imminent_retry_and_vanished_maker_fill_no_false_attr_or_cooldown()
{
    let t0 = 1_767_215_000_000_u64;
    let scope = OrderIdentityScope::portfolio("m24_r2_p1_2");
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };

    // Case A (Round 8 P1-2): `force_ioc = false` passive rotation exit starts at T0, then at T1
    // imminent funding cancels it with 0 fill and fires an IOC exit inside `step_sampled`.
    // Must NOT fabricate a completed cap rotation in `rotation_attribution`!
    {
        let clock = StepClock::new(t0);
        let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 30_000, false);
        cfg_a.exit_bp = 4.0;
        cfg_a.market_meta.funding_settlement.enabled = true;
        cfg_a.market_meta.funding_settlement.imminent_exit = ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 60_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 3.0,
            exit_edge_floor_bps: -20.0,
            force_ioc: true,
        };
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
        pa.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ZERO,
        });
        pa.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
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

        // Open SYM_A (+1.0).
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

        // Refresh open_valuation_valid_window within max_book_age_ms (5_000ms) before t_rot.
        let t_mid = t0 + 3_000;
        clock.set(t_mid);
        set_pair_books(&coords[0], t_mid, ("99.98", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_mid, ("99.99", "100.01"), ("99.99", "100.01"));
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

        // T0: force_ioc = false cap rotation rests a passive exit on SYM_A.
        let t_rot = t0 + 6_000;
        clock.set(t_rot);
        set_pair_books(&coords[0], t_rot, ("99.98", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_rot, ("99.75", "99.77"), ("99.98", "100.00"));
        policy.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 60_000,
            force_ioc: false,
            ..Default::default()
        };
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
        assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 1);

        // T1: Adverse funding enters imminent horizon -> preempts resting passive rotation at 0 fill
        //     and immediately executes an imminent-funding IOC exit!
        let t1 = t_rot + 500;
        clock.set(t1);
        coords[0]
            .primary_port()
            .set_funding_sample(Some(VenueLegFundingSample {
                rate_bps_per_period: 18.0, // long primary pays +18 bp!
                period_ms: 3_600_000,
                next_settlement_ms: t1 + 30_000,
                sampled_at_ms: t1,
            }));
        coords[0]
            .hedge_port()
            .set_funding_sample(Some(VenueLegFundingSample {
                rate_bps_per_period: 0.0,
                period_ms: 3_600_000,
                next_settlement_ms: t1 + 30_000,
                sampled_at_ms: t1,
            }));
        set_pair_books(&coords[0], t1, ("99.90", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t1, ("99.99", "100.01"), ("99.99", "100.01"));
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
        assert_eq!(coords[0].metrics().imminent_funding_passive_preempts, 1);
        assert_eq!(coords[0].metrics().imminent_funding_exits_emitted, 1);
        assert!(
            rot_state.finalize_attribution(&coords).is_none(),
            "imminent-funding IOC exit after 0-fill passive rotation cancel must NOT fabricate cap rotation"
        );
    }

    // Case B (Round 8 P1-2): Multi-poll pending_passive_preempt settles with maker fill-on-cancel
    // at T1 while challenger B has vanished (0 bp) -> MUST NOT arm cooldown_ms or promote B!
    {
        let clock = StepClock::new(t0);
        let cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 30_000, false);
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
        pa.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ONE, // maker fill-on-cancel on settle!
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

        let t_rest = t0 + 4_000;
        clock.set(t_rest);
        set_pair_books(
            &coords[0],
            t_rest,
            ("100.03", "100.05"),
            ("99.98", "100.00"),
        );
        set_pair_books(&coords[1], t_rest, ("99.99", "100.01"), ("99.99", "100.01"));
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

        // T0: Preempt with 1-poll cancel delay.
        let t_pre = t0 + 6_500;
        clock.set(t_pre);
        coords[0].primary_port().set_cancel_settle_delay_polls(1);
        set_pair_books(&coords[0], t_pre, ("99.98", "100.00"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_pre, ("99.75", "99.77"), ("99.98", "100.00"));
        policy.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 60_000,
            force_ioc: true,
            preempt_resting_passive_exit: true,
            ..Default::default()
        };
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

        // T1: Maker fill-on-cancel settles while challenger B has vanished (0 bp)!
        let t1 = t_pre + 100;
        clock.set(t1);
        set_pair_books(&coords[0], t1, ("99.98", "100.00"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t1, ("99.99", "100.01"), ("99.99", "100.01"));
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
        assert!(
            !rot_state.is_reentry_blocked(0, t1),
            "vanished challenger at maker fill-on-cancel must NOT lock out Slot 0 cooldown_ms"
        );
        assert!(
            rot_state.active_challenger(t1).is_none(),
            "vanished challenger must NOT be promoted"
        );
    }
}
