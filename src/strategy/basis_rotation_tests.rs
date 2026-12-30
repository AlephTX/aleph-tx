//! Unit tests for Milestone 22A [`CapRotationConfig`] and [`select_cap_rotation`] economics.

use super::*;
use crate::strategy::basis_core::NormalizedLegBook;
use rust_decimal::Decimal;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn enabled_cfg() -> CapRotationConfig {
    CapRotationConfig {
        enabled: true,
        min_hold_dwell_ms: 60_000,
        min_net_rotation_gain_bps: 5.0,
        exit_edge_floor_bps: -10.0,
        max_incumbent_carry_bps: None,
        cooldown_ms: 60_000,
        force_ioc: true,
        ..Default::default()
    }
}

fn inc(slot_idx: usize, open_ntl: f64, close_l2_bp: f64) -> RotationIncumbentCandidate {
    RotationIncumbentCandidate {
        slot_idx,
        open_notional_usd: open_ntl,
        hold_ms: 120_000,
        eff_voluntary_exit_bp: 2.0,
        close_l1_edge_bp: close_l2_bp,
        close_l2_vwap_edge_bp: close_l2_bp,
        incumbent_carry_bps: 0.0,
        partial: None,
    }
}

fn chal(slot_idx: usize, net_edge_bp: f64, req_usd: f64) -> RotationChallengerCandidate {
    RotationChallengerCandidate {
        slot_idx,
        net_edge_bp,
        expected_exit_bp_floor: 0.0,
        requested_notional_usd: req_usd,
        min_executable_notional_usd: req_usd,
    }
}

#[test]
fn m22_p22a_config_validation_and_default_serde_omission() {
    let def = CapRotationConfig::default();
    assert!(!def.enabled);
    assert!(def.is_default());
    def.validate().unwrap();

    // Rejects zero gain when enabled, NaN, out-of-range floors, and excessive dwell/cooldown.
    for mut bad in [
        CapRotationConfig {
            enabled: true,
            min_net_rotation_gain_bps: 0.0,
            ..def
        },
        CapRotationConfig {
            enabled: true,
            min_net_rotation_gain_bps: f64::NAN,
            ..def
        },
        CapRotationConfig {
            exit_edge_floor_bps: -501.0,
            ..def
        },
        CapRotationConfig {
            max_incumbent_carry_bps: Some(f64::INFINITY),
            ..def
        },
        CapRotationConfig {
            min_hold_dwell_ms: 86_400_001,
            ..def
        },
        CapRotationConfig {
            cooldown_ms: 86_400_001,
            ..def
        },
    ] {
        assert!(bad.validate().is_err(), "expected invalid: {bad:?}");
        bad.enabled = false;
        if bad.min_net_rotation_gain_bps == 0.0 {
            assert!(bad.validate().is_ok());
        }
    }
}

#[test]
fn m22_p22a_rotation_math_size_scaling_dwell_floor_carry_and_target_bp() {
    let cfg = enabled_cfg();
    let now_ms = 200_000;

    // 1. Equal size ($100 vs $100): inc eff_exit=2, close=-1 => sacrifice=3. Chal=12 => gain=9 >= 5.
    // Exact target_exit_bp = (2 - (12 - 0 - 5)).max(-10) = -5.0 bp!
    let d = select_cap_rotation(
        &cfg,
        now_ms,
        None,
        &[inc(0, 100.0, -1.0)],
        &[chal(1, 12.0, 100.0)],
        |_, _| Some(100.0),
    )
    .expect("rotation must trigger");
    assert_eq!(d.incumbent_slot_idx, 0);
    assert_eq!(d.challenger_slot_idx, 1);
    assert!((d.net_rotation_gain_bps - 9.0).abs() < 1e-9);
    assert!((d.target_exit_bp - (-5.0)).abs() < 1e-9);
    assert!(d.force_ioc);

    // 2. Capital-scaling anti-destruction guard: $100 incumbent vs $20 challenger -> scale = 0.20,
    // effective chal = 12 * 0.20 = 2.4 bp < sacrifice 3.0 bp -> MUST NOT rotate!
    assert!(
        select_cap_rotation(
            &cfg,
            now_ms,
            None,
            &[inc(0, 100.0, -1.0)],
            &[chal(1, 12.0, 20.0)],
            |_, _| Some(100.0),
        )
        .is_none()
    );

    // 3. Dwell guard: hold_ms < min_hold_dwell_ms blocks rotation.
    let mut young = inc(0, 100.0, -1.0);
    young.hold_ms = 59_999;
    assert!(
        select_cap_rotation(
            &cfg,
            now_ms,
            None,
            &[young],
            &[chal(1, 20.0, 100.0)],
            |_, _| Some(100.0)
        )
        .is_none()
    );

    // 4. Hard spread-blowout floor: L2 VWAP below exit_edge_floor_bps (-10.0) blocks even for huge chal.
    let mut blown = inc(0, 100.0, -1.0);
    blown.close_l2_vwap_edge_bp = -10.5;
    assert!(
        select_cap_rotation(
            &cfg,
            now_ms,
            None,
            &[blown],
            &[chal(1, 50.0, 100.0)],
            |_, _| Some(100.0)
        )
        .is_none()
    );

    // 5. Naturally exiting incumbent (L1 & L2 >= eff_voluntary_exit_bp) is skipped.
    assert!(
        select_cap_rotation(
            &cfg,
            now_ms,
            None,
            &[inc(0, 100.0, 2.5)],
            &[chal(1, 25.0, 100.0)],
            |_, _| Some(100.0),
        )
        .is_none()
    );

    // 6. Positive-carry ceiling shields strong carry incumbent; adverse carry makes rotation cheaper.
    let mut carry_cfg = cfg;
    carry_cfg.max_incumbent_carry_bps = Some(2.0);
    let mut pos_carry = inc(0, 100.0, -1.0);
    pos_carry.incumbent_carry_bps = 3.0;
    assert!(
        select_cap_rotation(
            &carry_cfg,
            now_ms,
            None,
            &[pos_carry],
            &[chal(1, 30.0, 100.0)],
            |_, _| Some(100.0),
        )
        .is_none()
    );
    let mut adv_carry = inc(0, 100.0, -2.0);
    adv_carry.incumbent_carry_bps = -4.0; // sacrifice = 4 - 4 = 0 bp
    let d_adv = select_cap_rotation(
        &carry_cfg,
        now_ms,
        None,
        &[adv_carry],
        &[chal(1, 6.0, 100.0)],
        |_, _| Some(100.0),
    )
    .expect("adverse carry reduces sacrifice");
    assert!((d_adv.net_rotation_gain_bps - 6.0).abs() < 1e-9);

    // 7. Cooldown enforcement & single-winner selection among multiple incumbents.
    assert!(
        select_cap_rotation(
            &cfg,
            now_ms,
            Some(now_ms - 59_999),
            &[inc(0, 100.0, -1.0)],
            &[chal(1, 20.0, 100.0)],
            |_, _| Some(100.0),
        )
        .is_none()
    );
    let winner = select_cap_rotation(
        &cfg,
        now_ms,
        Some(now_ms - 60_000),
        &[inc(0, 100.0, -4.0), inc(2, 100.0, 0.5)],
        &[chal(1, 15.0, 100.0)],
        |_, _| Some(100.0),
    )
    .expect("cheaper incumbent 2 must win");
    assert_eq!(winner.incumbent_slot_idx, 2);
    assert_eq!(winner.challenger_slot_idx, 1);

    // 8. Non-unlocking incumbent (post_close_unlocked_cap returns None or < min_executable) rejected.
    assert!(
        select_cap_rotation(
            &cfg,
            now_ms,
            None,
            &[inc(0, 100.0, -1.0)],
            &[chal(1, 20.0, 100.0)],
            |_, _| Some(90.0),
        )
        .is_none()
    );

    // 9. L2 crossing close edge helper checks depth across full clip.
    let p_book = NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: dec("99.99"),
        bid_sz: dec("1.0"),
        ask_px: dec("100.01"),
        ask_sz: dec("10.0"),
        bids: vec![(dec("99.99"), dec("1.0")), (dec("99.80"), dec("10.0"))],
        asks: vec![(dec("100.01"), dec("10.0"))],
    };
    let h_book = NormalizedLegBook::from_l1(
        now_ms,
        now_ms,
        dec("99.99"),
        dec("10.0"),
        dec("100.00"),
        dec("10.0"),
    )
    .unwrap();
    let (l1, l2) = evaluate_incumbent_close_edges(&p_book, &h_book, 1, dec("2.0"), 30.0).unwrap();
    assert!((l1 - (-1.0)).abs() < 1e-6);
    assert!(
        l2 < -9.0,
        "L2 VWAP across 2.0 must reflect deeper 99.80 level: {l2}"
    );
}

#[test]
fn m23_p23a_partial_tranche_economics_stub_safety_and_p23b_config_validation() {
    let now_ms = 200_000;
    let mut cfg_full = enabled_cfg();
    cfg_full.allow_partial_tranche = false;
    let mut cfg_partial = enabled_cfg();
    cfg_partial.allow_partial_tranche = true;

    // 1. Default serde omits both new M23 fields; preempt_resting_passive_exit requires force_ioc.
    let def_json = serde_json::to_string(&CapRotationConfig::default()).unwrap();
    assert!(!def_json.contains("allow_partial_tranche"));
    assert!(!def_json.contains("preempt_resting_passive_exit"));
    let bad_preempt = CapRotationConfig {
        enabled: true,
        force_ioc: false,
        preempt_resting_passive_exit: true,
        ..Default::default()
    };
    assert!(bad_preempt.validate().is_err());
    let mut disabled_preempt = bad_preempt;
    disabled_preempt.enabled = false;
    assert!(disabled_preempt.validate().is_ok());

    // 2. Multi-clip $300 incumbent vs $100 challenger (+15 bp):
    //    Full unwind dilutes scale_ratio = 100/300 = 1/3 => gain = 5 - 3 = 2 < 5 (blocked!).
    //    Partial tranche unwinds 1.0 of 3.0 ($100) => scale_ratio = 1.0 => gain = 15 - 3 = 12 >= 5!
    let mut inc3 = inc(0, 300.0, -1.0);
    inc3.partial = Some(RotationIncumbentPartialSpec {
        close_qty: dec("3.0"),
        shared_step: dec("0.1"),
        min_partial_qty: dec("0.1"),
        min_remaining_qty: dec("0.1"),
        dust_qty: dec("0.05"),
    });
    assert!(
        select_cap_rotation_with_tranches(
            &cfg_full,
            now_ms,
            None,
            &[inc3],
            &[chal(1, 15.0, 100.0)],
            |_, _, f| Some(300.0 * f),
            |_, _| Some((-1.0, -1.0)),
        )
        .is_none(),
        "full unwind must be blocked by 1/3 capital dilution"
    );
    let d_part = select_cap_rotation_with_tranches(
        &cfg_partial,
        now_ms,
        None,
        &[inc3],
        &[chal(1, 15.0, 100.0)],
        |_, _, f| Some(300.0 * f),
        |_, _| Some((-1.0, -1.0)),
    )
    .expect("partial tranche must unlock $100 challenger by unwinding 1.0 of 3.0");
    assert_eq!(d_part.max_close_qty, Some(dec("1.0")));
    assert!((d_part.net_rotation_gain_bps - 12.0).abs() < 1e-6);

    // 3. Heterogeneous IMR margin cap: $200 @ 0.10 IMR ($20 margin) vs $50 @ 0.20 IMR ($10 margin)
    //    needs release_frac = 0.50 (1.0 of 2.0 => $100 tranche), scale_ratio = 50 / 100 = 0.50.
    let mut inc_mgn = inc(0, 200.0, -1.0);
    inc_mgn.partial = Some(RotationIncumbentPartialSpec {
        close_qty: dec("2.0"),
        shared_step: dec("0.1"),
        min_partial_qty: dec("0.1"),
        min_remaining_qty: dec("0.1"),
        dust_qty: dec("0.05"),
    });
    let d_mgn = select_cap_rotation_with_tranches(
        &cfg_partial,
        now_ms,
        None,
        &[inc_mgn],
        &[chal(1, 20.0, 50.0)],
        |_, _, f| Some((200.0 * f * 0.10) / 0.20),
        |_, _| Some((-1.0, -1.0)),
    )
    .expect("heterogeneous IMR partial tranche must trigger");
    assert_eq!(d_mgn.max_close_qty, Some(dec("1.0")));
    assert!((d_mgn.net_rotation_gain_bps - 7.0).abs() < 1e-6);

    // 4. Stub-safety guard: remaining 0.3 < min_remaining_qty (0.5) escalates cleanly to full close.
    let mut inc_stub = inc(0, 120.0, -1.0);
    inc_stub.partial = Some(RotationIncumbentPartialSpec {
        close_qty: dec("1.2"),
        shared_step: dec("0.1"),
        min_partial_qty: dec("0.1"),
        min_remaining_qty: dec("0.5"),
        dust_qty: dec("0.05"),
    });
    let d_stub = select_cap_rotation_with_tranches(
        &cfg_partial,
        now_ms,
        None,
        &[inc_stub],
        &[chal(1, 20.0, 90.0)],
        |_, _, f| Some(120.0 * f),
        |_, _| Some((-1.0, -1.0)),
    )
    .expect("unsafe partial stub must escalate cleanly to full unwind");
    assert_eq!(d_stub.max_close_qty, None);

    // 5. Thin L2 on full 3-clip (-20 bp < floor -10 bp) vs healthy L2 on 1-clip partial (-1 bp):
    //    Full unwind blocked; partial tranche re-evaluates L2 on 1.0 qty and passes cleanly!
    let mut inc_thin = inc3;
    inc_thin.close_l2_vwap_edge_bp = -20.0;
    assert!(
        select_cap_rotation_with_tranches(
            &cfg_full,
            now_ms,
            None,
            &[inc_thin],
            &[chal(1, 25.0, 100.0)],
            |_, _, f| Some(300.0 * f),
            |_, q| Some((-1.0, if q <= dec("1.0") { -1.0 } else { -20.0 })),
        )
        .is_none()
    );
    let d_thin = select_cap_rotation_with_tranches(
        &cfg_partial,
        now_ms,
        None,
        &[inc_thin],
        &[chal(1, 25.0, 100.0)],
        |_, _, f| Some(300.0 * f),
        |_, q| Some((-1.0, if q <= dec("1.0") { -1.0 } else { -20.0 })),
    )
    .expect("1-clip tranche with clean L2 must pass even when 3-clip full L2 is thin");
    assert_eq!(d_thin.max_close_qty, Some(dec("1.0")));
}
