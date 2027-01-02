//! Milestone 25 Round 2 live regression tests closing Orbit Carbon High Round 10 `[P1-1]`:
//! `Hold { reason: "reconcile_due" }` deferral on the promoted challenger MUST preserve both
//! `pending_challenger` priority and `active_capture` while inside `cooldown_ms`, allowing the
//! deferred entry fill to convert cleanly (while still expiring if `now_ms >= until_ms`).

use super::super::*;
use crate::runtime::pair_basis_portfolio::types::RotationStepCtx;
use crate::runtime::venue_port::LegRole;
use crate::strategy::kalman_basis::SessionRegime;

#[tokio::test]
async fn m25_r2_p1_1_reconcile_due_preserves_active_capture_and_priority_until_deferred_fill() {
    let t0 = 1_767_225_000_000_u64;
    let scope = OrderIdentityScope::portfolio("m25_r2_p1_1");
    let mut cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 0, false);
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
    let mut rot_state = PortfolioRotationState::new(2);
    coords[0].primary_port().set_position(dec("1.0"));
    coords[0].hedge_port().set_position(dec("-1.0"));
    coords[0].reconcile_from_venues(t0).await.unwrap();
    set_pair_books(&coords[0], t0, ("99.98", "100.02"), ("99.98", "100.00"));
    let _ = coords[0]
        .step(t0, None, SessionRegime::UsRth)
        .await
        .unwrap();
    set_pair_books(
        &coords[0],
        t0 + 1_000,
        ("100.00", "100.02"),
        ("99.98", "100.00"),
    );
    set_pair_books(
        &coords[1],
        t0 + 1_000,
        ("99.76", "99.78"),
        ("99.98", "100.00"),
    );
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };
    let tele = mk_telemetry(&coords, caps, t0);
    let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
    let policy = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 0,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 60_000,
            force_ioc: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let retry = vec![0_u64; 2];
    let clock = StepClock::new(t0 + 1_000);
    let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let mut rot_plan = rot_state.plan_tick_plan_with_overlay(
        &coords,
        &tele,
        &dl,
        caps,
        policy,
        &retry,
        None,
        t0 + 1_000,
        &mut fx,
    );
    assert!(rot_plan.is_some());
    let mut dirty = false;
    let rot_ctx = RotationStepCtx {
        telemetry: &tele,
        daily_loss: &dl,
        external_daily_loss: None,
        caps,
        policy,
        slot_retry_after_ms: &retry,
        virtual_overlay: None,
    };
    let _ = rot_ctx
        .step_slot_with_rotation(
            0,
            &[0, 1],
            &mut dirty,
            &mut rot_plan,
            &mut coords,
            &mut rot_state,
            &clock,
            None,
            &mut fx,
            |_, _| crate::strategy::pair_basis::EntryGateDecision::Allow,
        )
        .await
        .unwrap();
    assert_eq!(rot_state.active_challenger(t0 + 1_100), Some(1));

    // Challenger gets deferred by `reconcile_due`: MUST preserve priority & open capture!
    let rec_hold = PairStepOutcome::Hold {
        reason: "reconcile_due".into(),
    };
    rot_state.on_slot_stepped(1, &coords, Some(&rec_hold), false, t0 + 1_200);
    assert_eq!(rot_state.active_challenger(t0 + 1_200), Some(1));

    // After reconcile finishes (still inside cooldown), Challenger executes entry -> converts!
    let enter_out = PairStepOutcome::PairedExecuted {
        kind: "enter",
        first_leg: LegRole::Primary,
        first_leg_passive: false,
        first_filled: dec("1.0"),
        second_filled: dec("1.0"),
        orphan_unwound: Decimal::ZERO,
        residual: Decimal::ZERO,
        first_avg_px: Some(dec("99.78")),
        second_avg_px: Some(dec("99.98")),
        realized_edge_bps: Some(20.04),
        est_cycle_fee_bps: 0.0,
        est_fee_usd: 0.0,
        cash: Box::new(crate::strategy::pair_basis::PairCycleCash {
            fx_basis: "same_settlement_at_par",
            primary_is_buy: true,
            unwind_avg_px: None,
            trade_cash_usd: Some(dec("0.20")),
            est_fee_usd: Some(Decimal::ZERO),
            est_net_cash_usd: Some(dec("0.20")),
            gross_notional_usd: Some(dec("199.76")),
            entry_unwind_round_trip_usd: None,
        }),
        exec_ms: t0 + 1_500,
    };
    rot_state.on_slot_stepped(1, &coords, Some(&enter_out), false, t0 + 1_500);
    assert_eq!(rot_state.active_challenger(t0 + 1_500), None);
    let attr = rot_state
        .finalize_attribution(&coords)
        .expect("reconcile_due deferred conversion attribution");
    assert!(attr.conservation_invariants_hold());
    assert_eq!(attr.total_rotations, 1);
    assert_eq!(attr.total_challengers_filled, 1);
    assert_eq!(attr.total_priority_windows_expired, 0);
}
