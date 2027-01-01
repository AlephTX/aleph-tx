//! Milestone 26A unit tests for opt-in bounded two-incumbent split-release co-sizing,
//! half-surplus simultaneous worst-case slippage bounds, non-redundancy, resting-passive
//! exclusion, and pro-rata multi-incumbent attribution conservation.

use super::*;
use rust_decimal::Decimal;

fn pair_cfg() -> CapRotationConfig {
    CapRotationConfig {
        enabled: true,
        min_hold_dwell_ms: 10_000,
        min_net_rotation_gain_bps: 5.0,
        exit_edge_floor_bps: -10.0,
        max_incumbent_carry_bps: None,
        cooldown_ms: 30_000,
        force_ioc: true,
        allow_partial_tranche: false,
        preempt_resting_passive_exit: false,
        allow_downsized_challenger: false,
        max_incumbents_per_rotation: 2,
    }
}

#[test]
fn m26_a_config_validation_and_default_serde_omission_for_max_incumbents() {
    let def = CapRotationConfig::default();
    assert_eq!(def.max_incumbents_per_rotation, 1);
    assert!(def.is_default());
    def.validate().unwrap();
    let def_json = serde_json::to_string(&def).unwrap();
    assert!(
        !def_json.contains("max_incumbents_per_rotation"),
        "default max_incumbents_per_rotation=1 must be omitted from JSON: {def_json}"
    );

    // Reject 0 and >= 3 regardless of enabled flag.
    for bad_n in [0_usize, 3, 10] {
        let mut bad = def;
        bad.max_incumbents_per_rotation = bad_n;
        assert!(bad.validate().is_err(), "expected invalid count {bad_n}");
    }

    // Valid value 2 serializes and round-trips cleanly.
    let two = pair_cfg();
    two.validate().unwrap();
    let json2 = serde_json::to_string(&two).unwrap();
    assert!(json2.contains("\"max_incumbents_per_rotation\":2"));
    let parsed: CapRotationConfig = serde_json::from_str(&json2).unwrap();
    assert_eq!(parsed, two);
}

#[test]
fn m26_a_single_incumbent_has_strict_priority_and_max_1_disables_pair_fallback() {
    let inc_a = RotationIncumbentCandidate {
        slot_idx: 0,
        open_notional_usd: 100.0,
        hold_ms: 20_000,
        eff_voluntary_exit_bp: 4.0,
        close_l1_edge_bp: 0.0,
        close_l2_vwap_edge_bp: Some(0.0),
        incumbent_carry_bps: 0.0,
        partial: None,
    };
    let inc_b = RotationIncumbentCandidate {
        slot_idx: 1,
        open_notional_usd: 100.0,
        hold_ms: 20_000,
        eff_voluntary_exit_bp: 4.0,
        close_l1_edge_bp: -1.0,
        close_l2_vwap_edge_bp: Some(-1.0),
        incumbent_carry_bps: 0.0,
        partial: None,
    };
    let chal = RotationChallengerCandidate {
        slot_idx: 2,
        net_edge_bp: 22.0,
        expected_exit_bp_floor: 0.0,
        requested_notional_usd: 150.0,
        min_executable_notional_usd: 150.0,
    };

    // Case 1: Fragmented cap ($100 + $100) blocking a $150 challenger -> neither single suffices.
    let cap_unlock = |releases: &[(usize, f64)], _chal_idx: usize| {
        let sum: f64 = releases.iter().map(|&(_, f)| 100.0 * f).sum();
        (sum + 1e-6 >= 150.0).then_some(UnlockedChallengerAllocation {
            executable_notional_usd: 150.0,
            net_edge_bp: 22.0,
        })
    };
    let mut cfg1 = pair_cfg();
    cfg1.max_incumbents_per_rotation = 1;
    assert!(
        select_cap_rotation_plan(
            &cfg1,
            100_000,
            None,
            &[inc_a, inc_b],
            &[true, true],
            &[chal],
            cap_unlock,
            |_, _| None,
        )
        .is_none(),
        "max_incumbents_per_rotation=1 must never trigger 2-incumbent fallback"
    );

    let cfg2 = pair_cfg();
    let plan2 = select_cap_rotation_plan(
        &cfg2,
        100_000,
        None,
        &[inc_a, inc_b],
        &[true, true],
        &[chal],
        cap_unlock,
        |_, _| None,
    )
    .expect("max_incumbents_per_rotation=2 must unlock fragmented $150 challenger");
    assert_eq!(plan2.legs.len(), 2);
    assert!(plan2.is_pair());
    let hurdle = plan2
        .release_hurdle
        .expect("pair plan must retain shared PairReleaseHurdle");
    let leg_b = plan2.legs[1];
    // (a) Unchanged quote keeps original target_exit_bp (settled or in-flight).
    assert_eq!(
        hurdle.tighten_second_leg_target(leg_b, None, 150.0, 22.0),
        Some(leg_b.target_exit_bp)
    );
    assert_eq!(
        hurdle.tighten_second_leg_target(leg_b, Some(5.0), 150.0, 22.0),
        Some(leg_b.target_exit_bp)
    );
    // (b) Carbon R3 Counterexample 1: post-Leg-1 fee shrinks venue-capped notional by $0.05
    // (150.0 -> 149.95) on unchanged quotes -> MUST tighten target instead of falsely aborting!
    let t_fee_inflight = hurdle
        .tighten_second_leg_target(leg_b, None, 149.95, 22.0)
        .expect("in-flight fee shrink must tighten Leg 2 instead of falsely aborting");
    assert!(t_fee_inflight > leg_b.target_exit_bp);
    assert_eq!(
        hurdle.tighten_second_leg_target(leg_b, Some(5.0), 149.95, 22.0),
        Some(leg_b.target_exit_bp)
    );
    // (c) Carbon R3 Counterexample 2: high-surplus 40 bp challenger ticking -0.01 bp to 39.99 bp
    // while Leg 1 is in-flight tightens Leg 2 by +0.02 bp and preserves exact min_net_gain.
    let mut wide_cfg = pair_cfg();
    wide_cfg.exit_edge_floor_bps = -50.0;
    let inc_wide_a = RotationIncumbentCandidate {
        close_l1_edge_bp: 2.0,
        close_l2_vwap_edge_bp: Some(2.0),
        ..inc_a
    };
    let inc_wide_b = RotationIncumbentCandidate {
        close_l1_edge_bp: 2.0,
        close_l2_vwap_edge_bp: Some(2.0),
        ..inc_b
    };
    let chal_wide = RotationChallengerCandidate {
        net_edge_bp: 40.0,
        requested_notional_usd: 200.0,
        min_executable_notional_usd: 150.0,
        ..chal
    };
    let wide_plan = select_cap_rotation_plan(
        &wide_cfg,
        100_000,
        None,
        &[inc_wide_a, inc_wide_b],
        &[true, true],
        &[chal_wide],
        |releases, _| {
            let sum: f64 = releases.iter().map(|&(_, f)| 100.0 * f).sum();
            (sum + 1e-6 >= 150.0).then_some(UnlockedChallengerAllocation {
                executable_notional_usd: sum.min(200.0),
                net_edge_bp: 40.0,
            })
        },
        |_, _| None,
    )
    .expect("wide surplus pair plan");
    let wide_h = wide_plan.release_hurdle.unwrap();
    let wide_b = wide_plan.legs[1];
    let t_tick = wide_h
        .tighten_second_leg_target(wide_b, None, 200.0, 39.99)
        .expect("-0.01 bp micro-tick on +33 bp surplus MUST tighten, never abort");
    assert!(
        (t_tick - (wide_b.target_exit_bp + 0.02)).abs() < 1e-9,
        "expected +0.02 bp tightening, got {} vs {}",
        t_tick,
        wide_b.target_exit_bp
    );
    // (d) Moderate decay where in-flight Leg 1 worst-case leaves insufficient budget for Leg 2
    // (`credit = 12.0`, `worst_1 = 11.5`, `max_worst_2 = 2.5 < planned_2 = 5.0` -> abort), whereas
    // settled Leg 1 at `realized_sac = 5.0` STILL admits Leg 2 with tightened `target = -5.0`
    // (`ref_exit_bp = -1.0`, `slack_2 = 4.0`, strictly tighter than original `-7.5`)!
    assert!(
        hurdle
            .tighten_second_leg_target(leg_b, None, 150.0, 16.0)
            .is_none()
    );
    let t_settled = hurdle
        .tighten_second_leg_target(leg_b, Some(5.0), 150.0, 16.0)
        .expect("settled Leg 1 at 5 bp must still fund Leg 2 at 16 bp with tightened target");
    assert!((t_settled - (-5.0)).abs() < 1e-9);
    assert!(t_settled > leg_b.target_exit_bp);
    // Only the exact first tranche of this plan may free unused slippage.
    let qty = Decimal::ONE;
    for edge in [None, Some(f64::NAN), Some(f64::INFINITY)] {
        let pending = plan2
            .clone()
            .after_dispatch(0, qty, Some((qty, edge)))
            .unwrap();
        assert!(pending.first_sacrifice_bps.is_none());
        assert!(
            hurdle
                .tighten_second_leg_target(leg_b, pending.first_sacrifice_bps, 150.0, 16.0)
                .is_none()
        );
    }
    let confirmed = plan2
        .clone()
        .after_dispatch(0, qty, Some((qty, Some(-1.0))))
        .unwrap();
    assert_eq!(confirmed.first_sacrifice_bps, Some(5.0));
    assert_eq!(
        hurdle.tighten_second_leg_target(leg_b, confirmed.first_sacrifice_bps, 150.0, 16.0),
        Some(t_settled)
    );
    for actual in [Decimal::ZERO, Decimal::new(1, 1), Decimal::TWO] {
        assert!(
            plan2
                .clone()
                .after_dispatch(0, qty, Some((actual, Some(4.0))))
                .is_none()
        );
    }
    assert!(plan2.clone().after_dispatch(0, qty, None).is_none());

    // (e) Severe decay (`12.0 bp -> credit 9.0 < planned_joint 5.0 + floor 5.0 = 10.0`),
    // shrunk notional (`75.0`), and non-finite inputs MUST abort even when Leg 1 settled cleanly.
    assert!(
        hurdle
            .tighten_second_leg_target(leg_b, Some(5.0), 150.0, 12.0)
            .is_none()
    );
    assert!(
        hurdle
            .tighten_second_leg_target(leg_b, Some(5.0), 75.0, 22.0)
            .is_none()
    );
    assert!(
        hurdle
            .tighten_second_leg_target(leg_b, Some(5.0), f64::NAN, 22.0)
            .is_none()
    );
    assert!(
        hurdle
            .tighten_second_leg_target(leg_b, Some(5.0), 150.0, f64::INFINITY)
            .is_none()
    );

    // Exact simultaneous worst-case slippage proof on both legs:
    // If leg 0 slips to `target_0` AND leg 1 slips to `target_1` simultaneously,
    // the realized notional-weighted joint net rotation gain MUST still clear
    // `min_net_rotation_gain_bps` and both targets MUST clear `exit_edge_floor_bps`.
    let (l0, l1) = (plan2.legs[0], plan2.legs[1]);
    assert!(l0.target_exit_bp >= cfg2.exit_edge_floor_bps - 1e-9);
    assert!(l1.target_exit_bp >= cfg2.exit_edge_floor_bps - 1e-9);
    let n0 = l0.planned_tranche_notional_usd;
    let n1 = l1.planned_tranche_notional_usd;
    let worst_sac0 = (inc_a.eff_voluntary_exit_bp - l0.target_exit_bp).max(0.0);
    let worst_sac1 = (inc_b.eff_voluntary_exit_bp - l1.target_exit_bp).max(0.0);
    let worst_joint_sac = (n0 * worst_sac0 + n1 * worst_sac1) / (n0 + n1);
    let chal_eff = 22.0 * (150.0 / (n0 + n1)).min(1.0);
    let worst_joint_gain = chal_eff - worst_joint_sac;
    assert!(
        worst_joint_gain >= cfg2.min_net_rotation_gain_bps - 1e-9,
        "simultaneous worst-case slippage gain {worst_joint_gain:.4} must clear floor {}",
        cfg2.min_net_rotation_gain_bps
    );

    // Case 2: When single incumbent DOES suffice, strict single-incumbent priority MUST return 1 leg.
    let chal_small = RotationChallengerCandidate {
        requested_notional_usd: 100.0,
        min_executable_notional_usd: 100.0,
        ..chal
    };
    let single_plan = select_cap_rotation_plan(
        &cfg2,
        100_000,
        None,
        &[inc_a, inc_b],
        &[true, true],
        &[chal_small],
        |releases, _| {
            let sum: f64 = releases.iter().map(|&(_, f)| 100.0 * f).sum();
            (sum + 1e-6 >= 100.0).then_some(UnlockedChallengerAllocation {
                executable_notional_usd: 100.0,
                net_edge_bp: 22.0,
            })
        },
        |_, _| None,
    )
    .expect("single incumbent should win");
    assert_eq!(single_plan.legs.len(), 1);
    assert_eq!(single_plan.legs[0].incumbent_slot_idx, 0);
}

#[test]
fn m26_a_pair_partial_split_non_redundancy_and_resting_passive_exclusion() {
    let mut cfg = pair_cfg();
    cfg.allow_partial_tranche = true;
    cfg.allow_downsized_challenger = false;

    let ps = RotationIncumbentPartialSpec {
        close_qty: Decimal::from(2),
        shared_step: Decimal::new(5, 1), // 0.5 step -> $50 per unit on $200 open position
        min_partial_qty: Decimal::new(5, 1),
        min_remaining_qty: Decimal::new(5, 1),
        dust_qty: Decimal::new(1, 2),
    };
    // Both incumbents hold $200 (2.0 qty), but L2 depth blows out past 1.0 qty ($100):
    // partial <= 1.0 clears -10 bp floor; full 2.0 breaches floor (`close_l2 = None`).
    // Challenger needs $150 -> single partial unlocks max $100 (insufficient),
    // pair partial ($100 from A + $50 from B = $150) unlocks exact $150!
    let inc_a = RotationIncumbentCandidate {
        slot_idx: 0,
        open_notional_usd: 200.0,
        hold_ms: 20_000,
        eff_voluntary_exit_bp: 4.0,
        close_l1_edge_bp: 1.0,
        close_l2_vwap_edge_bp: None,
        incumbent_carry_bps: 0.0,
        partial: Some(ps),
    };
    let inc_b = RotationIncumbentCandidate {
        slot_idx: 1,
        open_notional_usd: 200.0,
        hold_ms: 20_000,
        eff_voluntary_exit_bp: 4.0,
        close_l1_edge_bp: 0.0,
        close_l2_vwap_edge_bp: None,
        incumbent_carry_bps: 0.0,
        partial: Some(ps),
    };
    let chal = RotationChallengerCandidate {
        slot_idx: 2,
        net_edge_bp: 20.0,
        expected_exit_bp_floor: 0.0,
        requested_notional_usd: 150.0,
        min_executable_notional_usd: 150.0,
    };

    let eval_l2 = |inc_idx: usize, qty: Decimal| {
        if qty > Decimal::ONE {
            return Some((0.0, -20.0)); // breaches -10bp floor beyond 1.0 qty!
        }
        let edge = if inc_idx == 0 { 1.0 } else { 0.0 };
        Some((edge, edge))
    };
    let unlock = |releases: &[(usize, f64)], _| {
        let sum: f64 = releases.iter().map(|&(_, f)| 200.0 * f).sum();
        (sum + 1e-6 >= 150.0).then_some(UnlockedChallengerAllocation {
            executable_notional_usd: 150.0,
            net_edge_bp: 20.0,
        })
    };

    // Resting passive exit on slot 1 (`inc_pair_eligible[1] == false`) must block 2-incumbent pairing.
    assert!(
        select_cap_rotation_plan(
            &cfg,
            100_000,
            None,
            &[inc_a, inc_b],
            &[true, false],
            &[chal],
            unlock,
            eval_l2,
        )
        .is_none(),
        "resting passive incumbent must not participate in 2-incumbent split-release"
    );

    // With both non-resting, solver picks minimal partial split: 1.0 ($100) from cheaper A + 0.5 ($50) from B!
    let plan = select_cap_rotation_plan(
        &cfg,
        100_000,
        None,
        &[inc_a, inc_b],
        &[true, true],
        &[chal],
        unlock,
        eval_l2,
    )
    .expect("2-incumbent partial split-release should unlock $150 challenger");
    assert_eq!(plan.legs.len(), 2);
    let la = plan.leg_for_slot(0).unwrap();
    let lb = plan.leg_for_slot(1).unwrap();
    assert_eq!(la.max_close_qty, Some(Decimal::ONE));
    assert_eq!(lb.max_close_qty, Some(Decimal::new(5, 1)));
    assert!((la.planned_tranche_notional_usd - 100.0).abs() < 1e-6);
    assert!((lb.planned_tranche_notional_usd - 50.0).abs() < 1e-6);
    // A planned partial tranche can be first, but a partial fill of it cannot.
    let half = Decimal::new(5, 1);
    let next = plan
        .clone()
        .after_dispatch(1, Decimal::TWO, Some((half, Some(1.0))))
        .unwrap();
    assert_eq!(next.legs, vec![la]);
    assert!(
        plan.clone()
            .after_dispatch(1, Decimal::TWO, Some((Decimal::new(4, 1), Some(1.0))))
            .is_none()
    );
    // Joint sacrifice = (100 * 3.0 + 50 * 4.0) / 150 = 500 / 150 = 3.3333 bp -> joint gain = 16.6667 bp.
    assert!((plan.joint_net_rotation_gain_bps - (20.0 - 500.0 / 150.0)).abs() < 1e-6);

    // Non-redundancy invariant: if incumbent B contributes zero headroom (e.g. unrelated venue),
    // pair solver MUST reject pairing A with B even if A alone failed single-incumbent gain.
    let mut cfg_strict = pair_cfg();
    cfg_strict.min_net_rotation_gain_bps = 15.0;
    let inc_a_full = RotationIncumbentCandidate {
        close_l2_vwap_edge_bp: Some(-2.0), // sacrifice 6bp -> single gain 20*(100/200)-6 = 4 < 15
        partial: None,
        ..inc_a
    };
    let inc_b_unrelated = RotationIncumbentCandidate {
        close_l2_vwap_edge_bp: Some(0.0),
        partial: None,
        ..inc_b
    };
    assert!(
        select_cap_rotation_plan(
            &cfg_strict,
            100_000,
            None,
            &[inc_a_full, inc_b_unrelated],
            &[true, true],
            &[RotationChallengerCandidate {
                requested_notional_usd: 100.0,
                min_executable_notional_usd: 100.0,
                ..chal
            }],
            |releases, _| {
                // Only slot 0 shares challenger's venue; slot 1 adds ZERO headroom!
                let a_rel = releases
                    .iter()
                    .find(|&&(s, _)| s == 0)
                    .map_or(0.0, |&(_, f)| 200.0 * f);
                (a_rel + 1e-6 >= 100.0).then_some(UnlockedChallengerAllocation {
                    executable_notional_usd: 100.0,
                    net_edge_bp: 20.0,
                })
            },
            |_, _| None,
        )
        .is_none(),
        "redundant second incumbent adding zero headroom must never be paired"
    );
}

#[test]
fn m26_a_pro_rata_multi_incumbent_attribution_zero_double_counting_and_exact_conservation() {
    let mut acc = RotationAttributionAccumulator::default();
    // Leg A rotated $100 (sac 3.0 bp, exp gain 17.0 bp), Leg B rotated $50 (sac 4.0 bp, exp gain 16.0 bp)
    // to fund $150 challenger C at 20.0 bp realized net entry edge (exit floor 0.0).
    acc.record_rotation(RotationEvent {
        incumbent_slot_idx: 0,
        challenger_slot_idx: 2,
        is_partial: true,
        downsized_challenger: false,
        rotated_notional_usd: 100.0,
        realized_sacrifice_bps: 3.0,
        expected_net_gain_bps: 17.0,
    });
    acc.record_rotation(RotationEvent {
        incumbent_slot_idx: 1,
        challenger_slot_idx: 2,
        is_partial: true,
        downsized_challenger: false,
        rotated_notional_usd: 50.0,
        realized_sacrifice_bps: 4.0,
        expected_net_gain_bps: 16.0,
    });
    let caps = [
        PendingChallengerCapture {
            incumbent_slot_idx: 0,
            challenger_slot_idx: 2,
            rotated_notional_usd: 100.0,
            realized_sacrifice_bps: 3.0,
            expected_exit_bp_floor: 0.0,
            armed_ms: 1_000,
            until_ms: 31_000,
        },
        PendingChallengerCapture {
            incumbent_slot_idx: 1,
            challenger_slot_idx: 2,
            rotated_notional_usd: 50.0,
            realized_sacrifice_bps: 4.0,
            expected_exit_bp_floor: 0.0,
            armed_ms: 1_000,
            until_ms: 31_000,
        },
    ];
    acc.record_challenger_captures(
        &caps,
        ChallengerCaptureFill {
            captured_notional_usd: 150.0,
            realized_net_entry_edge_bps: Some(20.0),
        },
    );

    let sum = acc.finalize(&["INC_A", "INC_B", "CHAL_C"]).unwrap();
    assert!(sum.conservation_invariants_hold());
    assert_eq!(sum.total_rotations, 2);
    assert_eq!(sum.total_challengers_filled, 2);
    assert_eq!(sum.total_priority_windows_expired, 0);
    assert!((sum.total_rotated_notional_usd - 150.0).abs() < 1e-9);
    // ZERO double-counting: total captured notional MUST equal 150.0 (100.0 + 50.0), NOT 300.0!
    assert!((sum.total_captured_challenger_notional_usd - 150.0).abs() < 1e-9);
    assert!((sum.realized_challenger_entry_edge_bps - 20.0).abs() < 1e-9);
    // Exact zero-slippage identity: both per-pair and portfolio realized gain == expected gain!
    assert!((sum.realized_net_rotation_gain_bps - sum.expected_net_gain_bps).abs() < 1e-9);
    assert_eq!(sum.pairs.len(), 2);
    assert!((sum.pairs[0].captured_challenger_notional_usd - 100.0).abs() < 1e-9);
    assert!((sum.pairs[1].captured_challenger_notional_usd - 50.0).abs() < 1e-9);
    assert!(
        (sum.pairs[0].realized_net_rotation_gain_bps - sum.pairs[0].expected_net_gain_bps).abs()
            < 1e-9
    );
    assert!(
        (sum.pairs[1].realized_net_rotation_gain_bps - sum.pairs[1].expected_net_gain_bps).abs()
            < 1e-9
    );
}
