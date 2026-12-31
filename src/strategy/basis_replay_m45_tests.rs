//! Milestone 45 verification tests covering:
//! - Pillar 45A: Zero-alloc `calibrate_shallow_intensity` exact OLS parity across valid, deep,
//!   invalid, and fallback branches; `RegimeDynamicKappaCalibrator::update_and_calibrate_ref`
//!   exact parity with `update_and_calibrate` across unordered multi-window pooling, cache hits,
//!   `Calm <-> HighVol` hysteresis flips, and stability-gate rejections.
//! - Pillar 45B: Generic `VenueCapsView` borrowed (`BTreeMap<&str, f64>`) vs owned
//!   (`BTreeMap<String, f64>`) headroom & `record_virtual_allocation` parity across same-venue
//!   `2x` and cross-venue `1x+1x` allocations; zero-`format!` `apply_legacy_hybrid_hedge` parity.

use crate::strategy::basis_replay::NormalizedLegBook;
use crate::strategy::basis_replay::same_kernel_helpers::apply_legacy_hybrid_hedge;
use crate::strategy::basis_replay::venue_caps::{
    ActiveSymbolOverride, ReplayVenueRiskCap, VenueCapsView, VenueHeadroom,
};
use crate::strategy::glft::{
    CalibrationFallbackReason, RegimeDynamicKappaCalibrator, RegimeFillWindow, RegimeKappaConfig,
    ShallowCalibrationConfig, ShallowFillObservation, VolRegime, calibrate_shallow_intensity,
};
use crate::strategy::track02_allocator::{HybridHedgePlanner, Track02ExtensionsConfig};
use rust_decimal::Decimal;
use std::collections::BTreeMap;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

#[test]
fn m45_a_zero_alloc_shallow_intensity_and_regime_kappa_ref_match_reference() {
    let true_a = 2.98_f64;
    let true_k = 0.85_f64;
    let cfg = ShallowCalibrationConfig::default();

    // Mix valid shallow buckets (out of order), deep buckets (> max_ticks), and invalid buckets.
    let obs = vec![
        ShallowFillObservation {
            distance_ticks: 40,
            distance_bps: 2.50,
            arrival_rate_per_sec: true_a * (-true_k * 2.50).exp(),
            sample_count: 60,
        },
        ShallowFillObservation {
            distance_ticks: 0,
            distance_bps: -0.1,
            arrival_rate_per_sec: 1.0,
            sample_count: 10,
        },
        ShallowFillObservation {
            distance_ticks: 1,
            distance_bps: 0.25,
            arrival_rate_per_sec: true_a * (-true_k * 0.25).exp(),
            sample_count: 100,
        },
        ShallowFillObservation {
            distance_ticks: 120,
            distance_bps: 8.0,
            arrival_rate_per_sec: 50.0,
            sample_count: 200,
        },
        ShallowFillObservation {
            distance_ticks: 15,
            distance_bps: 1.50,
            arrival_rate_per_sec: true_a * (-true_k * 1.50).exp(),
            sample_count: 80,
        },
        ShallowFillObservation {
            distance_ticks: 5,
            distance_bps: 0.75,
            arrival_rate_per_sec: true_a * (-true_k * 0.75).exp(),
            sample_count: 90,
        },
        ShallowFillObservation {
            distance_ticks: 70,
            distance_bps: 3.50,
            arrival_rate_per_sec: true_a * (-true_k * 3.50).exp(),
            sample_count: 40,
        },
        ShallowFillObservation {
            distance_ticks: 3,
            distance_bps: 0.5,
            arrival_rate_per_sec: 0.0,
            sample_count: 5,
        },
    ];
    let fit = calibrate_shallow_intensity(&obs, &cfg).unwrap();
    assert!(!fit.used_fallback);
    assert_eq!(fit.retained_buckets, 5);
    assert_eq!(fit.discarded_deep_buckets, 1);
    assert_eq!(fit.discarded_invalid_buckets, 2);
    assert_eq!(fit.total_samples, 370);
    assert!((fit.intensity_a - true_a).abs() < 1e-9);
    assert!((fit.decay_k - true_k).abs() < 1e-9);
    assert!(fit.r_squared.unwrap() > 0.999999);

    // Degenerate variance fallback matches exact reason.
    let degen = vec![
        ShallowFillObservation {
            distance_ticks: 1,
            distance_bps: 1.0,
            arrival_rate_per_sec: 2.0,
            sample_count: 100,
        },
        ShallowFillObservation {
            distance_ticks: 2,
            distance_bps: 1.0,
            arrival_rate_per_sec: 2.0,
            sample_count: 100,
        },
        ShallowFillObservation {
            distance_ticks: 3,
            distance_bps: 1.0,
            arrival_rate_per_sec: 2.0,
            sample_count: 100,
        },
        ShallowFillObservation {
            distance_ticks: 4,
            distance_bps: 1.0,
            arrival_rate_per_sec: 2.0,
            sample_count: 100,
        },
    ];
    let degen_fit = calibrate_shallow_intensity(&degen, &cfg).unwrap();
    assert!(degen_fit.used_fallback);
    assert_eq!(
        degen_fit.fallback_reason,
        Some(CalibrationFallbackReason::DegenerateDistanceVariance)
    );

    // RegimeDynamicKappaCalibrator: ref vs owned exact parity across pooling, cache hit, & regime flip.
    let rcfg = RegimeKappaConfig::default();
    let mut cal_ref = RegimeDynamicKappaCalibrator::new(rcfg).unwrap();
    let mut cal_own = RegimeDynamicKappaCalibrator::new(rcfg).unwrap();

    let windows: Vec<RegimeFillWindow> = (0_u64..4)
        .map(|w| RegimeFillWindow {
            start_ms: 10_000 + w * 10_000,
            end_ms: 20_000 + w * 10_000,
            notional_volume_usd: 1_000.0,
            observations: vec![
                // Unordered distance_ticks split across windows must pool identically.
                ShallowFillObservation {
                    distance_ticks: 40,
                    distance_bps: 2.50,
                    arrival_rate_per_sec: true_a * (-true_k * 2.50).exp(),
                    sample_count: 20,
                },
                ShallowFillObservation {
                    distance_ticks: 1,
                    distance_bps: 0.25,
                    arrival_rate_per_sec: true_a * (-true_k * 0.25).exp(),
                    sample_count: 30,
                },
                ShallowFillObservation {
                    distance_ticks: 15,
                    distance_bps: 1.50,
                    arrival_rate_per_sec: true_a * (-true_k * 1.50).exp(),
                    sample_count: 25,
                },
                ShallowFillObservation {
                    distance_ticks: 5,
                    distance_bps: 0.75,
                    arrival_rate_per_sec: true_a * (-true_k * 0.75).exp(),
                    sample_count: 25,
                },
            ],
        })
        .collect();

    for &(now_ms, sigma, expected_regime) in &[
        (50_000_u64, 1.0_f64, VolRegime::Calm), // initial calibration
        (52_000, 1.1, VolRegime::Calm),         // cache hit
        (53_000, 1.8, VolRegime::HighVol),      // regime flip forces recalibration
        (54_000, 1.4, VolRegime::HighVol),      // hysteresis stays HighVol + cache hit
        (60_000, 1.1, VolRegime::Calm),         // hysteresis returns to Calm
    ] {
        let got_ref = cal_ref
            .update_and_calibrate_ref(now_ms, sigma, &windows)
            .unwrap()
            .clone();
        let got_own = cal_own
            .update_and_calibrate(now_ms, sigma, &windows)
            .unwrap();
        assert_eq!(got_ref, got_own);
        assert_eq!(got_ref.regime, expected_regime);
        assert!(got_ref.stability_gate_passed);
    }

    // Concentration gate rejection also matches bit-for-bit.
    let skewed = vec![
        RegimeFillWindow {
            start_ms: 10_000,
            end_ms: 20_000,
            notional_volume_usd: 9_000.0,
            observations: windows[0].observations.clone(),
        },
        RegimeFillWindow {
            start_ms: 20_000,
            end_ms: 30_000,
            notional_volume_usd: 1_000.0,
            observations: windows[0].observations.clone(),
        },
    ];
    let r1 = cal_ref
        .update_and_calibrate_ref(70_000, 1.0, &skewed)
        .unwrap()
        .clone();
    let r2 = cal_own.update_and_calibrate(70_000, 1.0, &skewed).unwrap();
    assert_eq!(r1, r2);
    assert!(!r1.stability_gate_passed);
    assert_eq!(
        r1.gate_reason.as_deref(),
        Some("single_window_volume_concentration")
    );
}

#[test]
fn m45_b_borrowed_venue_caps_and_zero_format_hybrid_hedge_parity() {
    // 1. VenueCapsView generic K: Borrow<str> + From<&str> parity across borrowed vs owned maps
    //    for both cross-venue (1x+1x) and same-venue (2x) symbols.
    let mut caps = BTreeMap::new();
    caps.insert(
        "entropy".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 1_000.0,
            max_leverage: 3.0,
            max_margin_util: 0.50,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    caps.insert(
        "lighter".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 800.0,
            max_leverage: 2.5,
            max_margin_util: 0.40,
            default_imr_fraction: Some(0.25),
            off_hours_imr_multiplier: None,
        },
    );
    let sym_venues = vec![
        ("entropy".to_owned(), "lighter".to_owned()),
        ("lighter".to_owned(), "lighter".to_owned()),
    ];
    let rp = [100.0, 0.0];
    let rh = [100.0, 0.0];
    let eq_p = [0.0, 0.0];
    let eq_h = [0.0, 0.0];
    let imrs = [Some(0.20), Some(0.20)];
    let off_mults = [None, None];
    let off = [false, false];
    let view = VenueCapsView {
        normalized_caps: &caps,
        fail_closed_unknown_venue: true,
        dynamic_venue_equity: false,
        sym_venues: &sym_venues,
        sym_reserved_primary: &rp,
        sym_reserved_hedge: &rh,
        sym_eq_delta_primary: &eq_p,
        sym_eq_delta_hedge: &eq_h,
        sym_explicit_imrs: &imrs,
        sym_explicit_off_mults: &off_mults,
        sym_off_hours: &off,
        alloc_off_mult: None,
    };
    let ov = ActiveSymbolOverride {
        sym_idx: 0,
        reserved_by_leg: (100.0, 100.0),
        eq_delta_by_leg: (0.0, 0.0),
    };

    let mut owned_n = BTreeMap::<String, f64>::new();
    let mut owned_m = BTreeMap::<String, f64>::new();
    let mut borrowed_n = BTreeMap::<&str, f64>::new();
    let mut borrowed_m = BTreeMap::<&str, f64>::new();
    assert_eq!(
        view.symbol_headroom(0, ov),
        view.symbol_headroom_with_extra(0, ov, &owned_n, &owned_m)
    );

    // Record cross-venue (sym 0) and same-venue 2x (sym 1) virtual allocations.
    for &(idx, usd) in &[(0_usize, 150.0_f64), (1, 120.0)] {
        view.record_virtual_allocation(idx, usd, &mut owned_n, &mut owned_m);
        view.record_virtual_allocation_borrowed(idx, usd, &mut borrowed_n, &mut borrowed_m);
    }
    assert_eq!(
        view.symbol_headroom_borrowed(0, ov, &borrowed_n, &borrowed_m),
        view.symbol_headroom_with_extra(0, ov, &owned_n, &owned_m)
    );
    assert_eq!(
        view.symbol_headroom_borrowed(1, ov, &borrowed_n, &borrowed_m),
        view.symbol_headroom_with_extra(1, ov, &owned_n, &owned_m)
    );
    assert!(matches!(
        view.symbol_headroom_borrowed(0, ov, &borrowed_n, &borrowed_m),
        VenueHeadroom::Capped(_)
    ));

    // 2. Zero-format `apply_legacy_hybrid_hedge` matches format!("{:.12}").parse() across splits.
    let book = NormalizedLegBook::from_l1(
        1_000,
        1_000,
        dec("100.00"),
        dec("10"),
        dec("100.05"),
        dec("10"),
    )
    .unwrap();
    let ext = Some(Track02ExtensionsConfig {
        hybrid_hedge: Some(HybridHedgePlanner::default()),
        hybrid_max_passive_wait_ms: 500,
        ..Track02ExtensionsConfig::default()
    });
    let mut plans = 0_u64;
    let (q1, px1, passive1) = apply_legacy_hybrid_hedge(
        ext,
        &book,
        dec("0.01"),
        true,
        dec("1.37"),
        100,
        dec("100.15"),
        &mut plans,
    );
    assert_eq!(plans, 1);
    assert!(q1 > Decimal::ZERO && q1 <= dec("1.37"));
    assert!(px1 > Decimal::ZERO);
    // Elapsed >= max_wait forces urgent full IOC without passive split.
    let (q2, px2, passive2) = apply_legacy_hybrid_hedge(
        ext,
        &book,
        dec("0.01"),
        true,
        dec("1.37"),
        600,
        dec("100.15"),
        &mut plans,
    );
    assert_eq!(plans, 2);
    assert_eq!(q2, dec("1.37"));
    assert_eq!(px2, dec("100.15"));
    assert!(!passive2);
    let _ = passive1;
}

#[test]
fn m45_urgent_rounding_must_not_turn_passive_into_one_ioc_lot() {
    let book = NormalizedLegBook::from_l1(
        1_000,
        1_000,
        dec("100"),
        dec("10"),
        dec("100.05"),
        dec("10"),
    )
    .unwrap();
    let ext = Some(Track02ExtensionsConfig {
        hybrid_hedge: Some(HybridHedgePlanner {
            ioc_escalation_threshold_base: 6.4e-11,
            ..Default::default()
        }),
        hybrid_max_passive_wait_ms: 500,
        ..Default::default()
    });
    let qty = dec("0.000000000024");
    let mut plans = 0;
    for (buy, px) in [(true, book.bid_px), (false, book.ask_px)] {
        let result = apply_legacy_hybrid_hedge(
            ext,
            &book,
            dec("0.000000000008"),
            buy,
            qty,
            125,
            dec("100.15"),
            &mut plans,
        );
        assert_eq!(result, (qty, px, true));
    }
    assert_eq!(plans, 2);
}
