//! Milestone 28 regression tests:
//! - Pillar 28A: leak-free causal warmup basis-volatility & PSD crisis-correlation calibrator
//!   (strict zero-lookahead, feed-delay boundary, zero gap forward-fill, FX scaling/skipping,
//!   non-PSD pairwise-missing correlation minimal identity shrinkage, end-to-end CLI -> OOS
//!   ablation workflow, and sealed holdout / symlink guards).
//! - Pillar 28B: execution-quality & stress-tail telemetry in `AblationKernelMetrics`,
//!   `DualKernelParityCheck`, Markdown rendering (`BE(bp)`, `Orph`, `RiskCap($)`), and
//!   backward-compatible JSON deserialization.

use super::m25::{mk_spec, seq_cfg};
use super::*;
use crate::strategy::basis_replay::risk_calibrator::{
    BasisPortfolioRiskCalibrationConfig, calibrate_basis_portfolio_risk_from_frames,
};
use crate::strategy::pair_basis::FxQuote;
use crate::strategy::portfolio_risk::{allocate_basis_portfolio_caps, is_positive_semidefinite};

#[path = "basis_replay_m28_b_tests.rs"]
mod b;

fn mk_basis_frame(now_ms: u64, basis_bps: f64) -> BasisReplayFrame {
    let h_mid = 100.0_f64;
    let p_mid = h_mid * (1.0 + basis_bps / 10_000.0);
    let pb = format!("{:.6}", p_mid - 0.005);
    let pa = format!("{:.6}", p_mid + 0.005);
    mk_frame(
        now_ms,
        (&pb, "20"),
        (&pa, "20"),
        ("99.995", "20"),
        ("100.005", "20"),
    )
}

fn mk_calib_cfg(
    total_cap_usd: f64,
    bucket_ms: u64,
    min_samples: usize,
) -> BasisPortfolioRiskCalibrationConfig {
    BasisPortfolioRiskCalibrationConfig {
        total_cap_usd,
        min_symbol_cap_usd: 25.0,
        max_symbol_cap_usd: 180.0,
        clip_fraction: 0.5,
        stress_rho_floor: 0.70,
        bucket_ms,
        min_samples,
        min_sigma_bps: 0.10,
        calibration_end_ms: None,
    }
}

#[test]
fn m28_a_strict_zero_lookahead_and_feed_delay_causality() {
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 71_000,
        eval_end_ms: 120_000,
        drain_end_ms: 130_000,
    };
    let cfg_mu = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    let cfg_nvda = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    let manifest = PortfolioReplayManifest {
        entries: vec![mk_spec("MU"), mk_spec("NVDA")],
        ..Default::default()
    };

    // 7 causal warmup buckets [1k..11k) .. [61k..71k) => 6 consecutive diffs.
    let mu_bps = [0.0, 1.5, -0.5, 2.0, 0.5, -1.0, 1.2];
    let nvda_bps = [0.0, 18.0, -14.0, 22.0, -10.0, 25.0, -15.0];
    let mut frames_mu: Vec<BasisReplayFrame> = mu_bps
        .iter()
        .enumerate()
        .map(|(b, &bp)| mk_basis_frame(1_500 + (b as u64) * 10_000, bp))
        .collect();
    let mut frames_nvda: Vec<BasisReplayFrame> = nvda_bps
        .iter()
        .enumerate()
        .map(|(b, &bp)| mk_basis_frame(1_500 + (b as u64) * 10_000, bp))
        .collect();
    // Append calm eval frames at t >= eval_start_ms.
    frames_mu.push(mk_basis_frame(71_000, 1.0));
    frames_mu.push(mk_basis_frame(81_000, 2.0));
    frames_nvda.push(mk_basis_frame(71_000, 1.0));
    frames_nvda.push(mk_basis_frame(81_000, 2.0));

    let calib = mk_calib_cfg(200.0, 10_000, 5);
    let clean = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_zero_lookahead",
        &manifest,
        &[cfg_mu.clone(), cfg_nvda.clone()],
        &[frames_mu.clone(), frames_nvda.clone()],
        &calib,
    )
    .expect("clean calibration must succeed");

    // Mutate EVERY eval frame (>= 71_000) wildly — output MUST remain bit-identical!
    let mut mutated_mu = frames_mu.clone();
    let mut mutated_nvda = frames_nvda.clone();
    mutated_mu[7] = mk_basis_frame(71_000, 9_500.0);
    mutated_mu[8] = mk_basis_frame(81_000, -4_000.0);
    mutated_nvda[7] = mk_basis_frame(71_000, -8_500.0);
    mutated_nvda[8] = mk_basis_frame(81_000, 9_900.0);
    let mutated = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_zero_lookahead",
        &manifest,
        &[cfg_mu.clone(), cfg_nvda.clone()],
        &[mutated_mu, mutated_nvda],
        &calib,
    )
    .expect("mutated eval frames must still succeed");

    assert_eq!(
        clean, mutated,
        "eval frames must never leak into calibration"
    );
    assert_eq!(clean.calibration_start_ms, 1_000);
    assert_eq!(clean.calibration_end_ms, 71_000);
    assert_eq!(clean.effective_bucket_cutoff_ms, 71_000);
    assert!(clean.raw_corr_is_psd);
    assert_eq!(clean.psd_shrinkage_alpha, 0.0);
    assert!(
        clean.per_symbol_stats[1].effective_sigma_bps
            > 5.0 * clean.per_symbol_stats[0].effective_sigma_bps
    );
    assert!(
        clean.plan.allocations[1].max_notional_usd < clean.plan.allocations[0].max_notional_usd,
        "high-vol NVDA must receive a tighter risk cap than low-vol MU"
    );

    // Feed-delay causality boundary: primary_feed_delay_ms=500 pushes a spike at t=70_700 past 71_000!
    let mut cfg_mu_delay = cfg_mu.clone();
    cfg_mu_delay.execution_latency.primary_feed_delay_ms = 500;
    let mut spike_after_cutoff = frames_mu.clone();
    spike_after_cutoff.insert(7, mk_basis_frame(70_700, 5_000.0));
    let delayed_clean = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_feed_delay",
        &manifest,
        &[cfg_mu_delay.clone(), cfg_nvda.clone()],
        &[spike_after_cutoff, frames_nvda.clone()],
        &calib,
    )
    .expect("feed-delayed spike past eval_start_ms must be excluded");
    assert!(
        (delayed_clean.per_symbol_stats[0].raw_sigma_bps - clean.per_symbol_stats[0].raw_sigma_bps)
            .abs()
            < 1e-12,
        "frame with now_ms + feed_delay >= calibration_end_ms must be excluded"
    );

    // Whereas a spike at t=70_400 arrives at 70_900 < 71_000 and MUST affect bucket 6.
    let mut spike_before_cutoff = frames_mu.clone();
    spike_before_cutoff.insert(7, mk_basis_frame(70_400, 500.0));
    let delayed_seen = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_feed_delay",
        &manifest,
        &[cfg_mu_delay, cfg_nvda.clone()],
        &[spike_before_cutoff, frames_nvda.clone()],
        &calib,
    )
    .unwrap();
    assert!(
        delayed_seen.per_symbol_stats[0].raw_sigma_bps
            > 10.0 * clean.per_symbol_stats[0].raw_sigma_bps
    );

    // Look-ahead calibration_end_ms > min_eval_start_ms MUST fail closed.
    let mut bad_end = calib;
    bad_end.calibration_end_ms = Some(71_001);
    assert!(
        calibrate_basis_portfolio_risk_from_frames(
            "W34-W40_m28_lookahead_err",
            &manifest,
            &[cfg_mu.clone(), cfg_nvda.clone()],
            &[frames_mu.clone(), frames_nvda.clone()],
            &bad_end,
        )
        .is_err()
    );

    // Earlier calibration_end_ms=61_000 (6 buckets => 5 diffs) succeeds and drops bucket 6.
    let mut early_end = calib;
    early_end.calibration_end_ms = Some(61_000);
    let early = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_early_end",
        &manifest,
        &[cfg_mu.clone(), cfg_nvda.clone()],
        &[frames_mu.clone(), frames_nvda.clone()],
        &early_end,
    )
    .unwrap();
    assert_eq!(early.calibration_end_ms, 61_000);
    assert_eq!(early.per_symbol_stats[0].diff_samples, 5);

    // R7 [P1-1] counterexamples:
    // (a) Future-stamped source_ms >= eval_start_ms within max_venue_clock_skew_ms MUST be skipped.
    let mut future_src = frames_mu.clone();
    let mut bad_src_f = mk_basis_frame(70_400, 4_000.0);
    bad_src_f.primary.source_ms = 72_000;
    future_src.insert(7, bad_src_f);
    let rep_src = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_future_src",
        &manifest,
        &[cfg_mu.clone(), cfg_nvda.clone()],
        &[future_src, frames_nvda.clone()],
        &calib,
    )
    .unwrap();
    assert_eq!(rep_src.per_symbol_stats[0].skipped_invalid_frames, 1);
    assert!(
        (rep_src.per_symbol_stats[0].raw_sigma_bps - clean.per_symbol_stats[0].raw_sigma_bps).abs()
            < 1e-12
    );

    // (b) Non-divisible span (calibration_end_ms=75_000, effective_bucket_cutoff_ms=71_000):
    // frame at now_ms=70_400 with future receipt_ms=73_000 MUST be skipped.
    let mut win_nondiv = win;
    win_nondiv.eval_start_ms = 75_000;
    let cfg_mu_nd = seq_cfg(win_nondiv, 100.0, 200.0, 10.0, 0, 0);
    let cfg_nv_nd = seq_cfg(win_nondiv, 100.0, 200.0, 10.0, 0, 0);
    let mut future_rcpt = frames_mu.clone();
    let mut bad_rcpt_f = mk_basis_frame(70_400, 4_000.0);
    bad_rcpt_f.primary.receipt_ms = 73_000;
    future_rcpt.insert(7, bad_rcpt_f);
    let rep_rcpt = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_future_rcpt",
        &manifest,
        &[cfg_mu_nd, cfg_nv_nd],
        &[future_rcpt, frames_nvda.clone()],
        &calib,
    )
    .unwrap();
    assert_eq!(rep_rcpt.effective_bucket_cutoff_ms, 71_000);
    assert_eq!(rep_rcpt.per_symbol_stats[0].skipped_invalid_frames, 1);
    assert!(
        (rep_rcpt.per_symbol_stats[0].raw_sigma_bps - clean.per_symbol_stats[0].raw_sigma_bps)
            .abs()
            < 1e-12
    );

    // (c) Future-stamped fx_quote.observed_at_ms >= eval_start_ms MUST be skipped as FX frame.
    let mut cfg_mu_fx = cfg_mu.clone();
    cfg_mu_fx.cross_stablecoin_fx = Some(ReplayCrossStablecoinFxConfig {
        enabled: true,
        max_fx_age_ms: 5_000,
        max_depeg_bps: 50.0,
    });
    let mut fx_mu: Vec<BasisReplayFrame> = frames_mu
        .iter()
        .cloned()
        .map(|mut f| {
            f.fx_quote = Some(FxQuote::new(1.0, 1.0, f.now_ms).with_sided_bbo(1.0, 1.0, 1.0, 1.0));
            f
        })
        .collect();
    let mut bad_fx_f = mk_basis_frame(70_400, 4_000.0);
    bad_fx_f.fx_quote =
        Some(FxQuote::new(1.0020, 1.0, 72_000).with_sided_bbo(1.0020, 1.0020, 1.0, 1.0));
    fx_mu.insert(7, bad_fx_f);
    let rep_fx = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_future_fx",
        &manifest,
        &[cfg_mu_fx, cfg_nvda.clone()],
        &[fx_mu, frames_nvda.clone()],
        &calib,
    )
    .unwrap();
    assert_eq!(rep_fx.per_symbol_stats[0].skipped_fx_frames, 1);
    assert!(
        (rep_fx.per_symbol_stats[0].raw_sigma_bps - clean.per_symbol_stats[0].raw_sigma_bps).abs()
            < 1e-12
    );

    // (d) Feed-delayed source_ms (`70_600 + 500 = 71_100 >= 71_000`) with valid `now_ms = 70_400`
    // (`visible_ms = 70_900 < 71_000`) MUST be skipped.
    let mut cfg_mu_delay2 = cfg_mu;
    cfg_mu_delay2.execution_latency.primary_feed_delay_ms = 500;
    let mut delayed_src = frames_mu.clone();
    let mut bad_dsrc_f = mk_basis_frame(70_400, 4_000.0);
    bad_dsrc_f.primary.source_ms = 70_600;
    delayed_src.insert(7, bad_dsrc_f);
    let rep_dsrc = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_delayed_src",
        &manifest,
        &[cfg_mu_delay2.clone(), cfg_nvda.clone()],
        &[delayed_src, frames_nvda.clone()],
        &calib,
    )
    .unwrap();
    assert_eq!(rep_dsrc.per_symbol_stats[0].skipped_invalid_frames, 1);
    assert!(
        (rep_dsrc.per_symbol_stats[0].raw_sigma_bps - clean.per_symbol_stats[0].raw_sigma_bps)
            .abs()
            < 1e-12
    );

    // (e) Out-of-order warmup frame after visible_ms >= effective_bucket_cutoff_ms MUST fail closed.
    let mut non_mono = frames_mu;
    non_mono.insert(7, mk_basis_frame(70_800, 1.0));
    non_mono.insert(8, mk_basis_frame(65_000, 1.0));
    assert!(
        calibrate_basis_portfolio_risk_from_frames(
            "W34-W40_m28_non_mono",
            &manifest,
            &[cfg_mu_delay2, cfg_nvda],
            &[non_mono, frames_nvda],
            &calib,
        )
        .is_err(),
        "post-visible-cutoff out-of-order warmup frame must fail closed"
    );
}

#[test]
fn m28_a_no_gap_forward_fill_fx_scaling_and_sigma_floor() {
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 10_000,
        eval_end_ms: 20_000,
        drain_end_ms: 25_000,
    };
    let mut cfg_a = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    cfg_a.cross_stablecoin_fx = Some(ReplayCrossStablecoinFxConfig {
        enabled: true,
        max_fx_age_ms: 2_000,
        max_depeg_bps: 25.0,
    });
    let cfg_b = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    let manifest = PortfolioReplayManifest {
        entries: vec![mk_spec("SYM_FX"), mk_spec("SYM_FLAT")],
        ..Default::default()
    };

    // Buckets 0,1,2, [gap at 3!], 4,5,6,7,8 => 8 populated buckets, only 6 consecutive diffs
    // (1, 2, 5, 6, 7, 8); the jump 2->4 MUST NOT create a diff!
    let mut frames_a = Vec::new();
    let seq_a: [(u64, f64); 8] = [
        (0, 0.0),
        (1, 2.0),
        (2, -1.0),
        (4, 90.0),
        (5, 94.0),
        (6, 91.0),
        (7, 96.0),
        (8, 92.0),
    ];
    for &(b, basis_bp) in &seq_a {
        let t = 1_200 + b * 1_000;
        // Native primary is quoted in USDT at fx=1.0010 (so native_mid = usd_mid / 1.0010).
        let fx_rate = 1.0010_f64;
        let usd_mid = 100.0 * (1.0 + basis_bp / 10_000.0);
        let native_mid = usd_mid / fx_rate;
        let pb = format!("{:.6}", native_mid - 0.005);
        let pa = format!("{:.6}", native_mid + 0.005);
        let mut f = mk_frame(
            t,
            (&pb, "20"),
            (&pa, "20"),
            ("99.995", "20"),
            ("100.005", "20"),
        );
        f.fx_quote = Some(FxQuote::new(fx_rate, 1.0, t).with_sided_bbo(fx_rate, fx_rate, 1.0, 1.0));
        frames_a.push(f);
    }
    // Inject one FX-missing frame in bucket 8 (must be skipped, not fallback to parity!)
    let mut bad_fx = mk_basis_frame(9_500, 500.0);
    bad_fx.fx_quote = None;
    frames_a.push(bad_fx);
    // Inject one stale primary book frame in bucket 8 (must be skipped!)
    let mut stale = mk_basis_frame(9_600, 500.0);
    stale.primary.source_ms = 100;
    stale.primary.receipt_ms = 100;
    stale.fx_quote = Some(FxQuote::new(1.001, 1.0, 9_600).with_sided_bbo(1.001, 1.001, 1.0, 1.0));
    frames_a.push(stale);

    // SYM_FLAT has strictly constant basis (0.0 bps) => raw_sigma=0 => floored to min_sigma_bps!
    let frames_b: Vec<BasisReplayFrame> = (0_u64..9)
        .map(|b| mk_basis_frame(1_200 + b * 1_000, 3.0))
        .collect();

    let calib = mk_calib_cfg(200.0, 1_000, 5);
    let rep = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_fx_gap",
        &manifest,
        &[cfg_a, cfg_b],
        &[frames_a, frames_b],
        &calib,
    )
    .expect("fx + gap calibration must succeed");

    let sa = &rep.per_symbol_stats[0];
    let sb = &rep.per_symbol_stats[1];
    assert_eq!(sa.populated_buckets, 8);
    assert_eq!(
        sa.diff_samples, 6,
        "gap at bucket 3 must not be forward-filled"
    );
    assert_eq!(sa.skipped_fx_frames, 1);
    assert_eq!(sa.skipped_invalid_frames, 1);
    // Exact diffs for SYM_FX: [2.0, -3.0, 4.0, -3.0, 5.0, -4.0] => mean=1/6, var=14.966666...
    let expected_diffs = [2.0_f64, -3.0, 4.0, -3.0, 5.0, -4.0];
    let mean = expected_diffs.iter().sum::<f64>() / 6.0;
    let expected_sigma = (expected_diffs
        .iter()
        .map(|x| (x - mean).powi(2))
        .sum::<f64>()
        / 5.0)
        .sqrt();
    assert!(
        (sa.raw_sigma_bps - expected_sigma).abs() < 0.02,
        "expected sigma {expected_sigma:.4}, got {:.4}",
        sa.raw_sigma_bps
    );
    assert!(!sa.sigma_floored);

    assert_eq!(sb.raw_sigma_bps, 0.0);
    assert!(sb.sigma_floored);
    assert_eq!(sb.effective_sigma_bps, calib.min_sigma_bps);
    assert_eq!(
        rep.fallback_pairs_count, 1,
        "zero-variance pair must fallback to rho=0"
    );
    assert_eq!(rep.request.corr[0][1], 0.0);
}

#[test]
fn m28_a_non_psd_pairwise_missing_corr_triggers_minimal_psd_shrinkage() {
    // 22 buckets of 1_000 ms: [1_000 .. 23_000)
    // Segment 1 (buckets 0..=6): A & B move identically (+1 corr), C missing
    // Segment 2 (buckets 8..=14): A & C move identically (+1 corr), B missing
    // Segment 3 (buckets 16..=21): B & C move oppositely (-1 corr), A missing
    // Pairwise empirical R_raw = [[1, 1, 1], [1, 1, -1], [1, -1, 1]] => min_eig = -1.0 (non-PSD!)
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 23_000,
        eval_end_ms: 30_000,
        drain_end_ms: 35_000,
    };
    let cfg = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    let manifest = PortfolioReplayManifest {
        entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B"), mk_spec("SYM_C")],
        ..Default::default()
    };

    let pattern = [0.0_f64, 5.0, -4.0, 8.0, -6.0, 9.0, -3.0];
    let mut fa = Vec::new();
    let mut fb = Vec::new();
    let mut fc = Vec::new();

    // Segment 1: buckets 0..=6 (A & B identical)
    for (k, &bp) in pattern.iter().enumerate() {
        let t = 1_200 + (k as u64) * 1_000;
        fa.push(mk_basis_frame(t, bp));
        fb.push(mk_basis_frame(t, bp));
    }
    // Segment 2: buckets 8..=14 (A & C identical)
    for (k, &bp) in pattern.iter().enumerate() {
        let t = 1_200 + (8 + k as u64) * 1_000;
        fa.push(mk_basis_frame(t, bp));
        fc.push(mk_basis_frame(t, bp));
    }
    // Segment 3: buckets 16..=21 (B & C opposite; 6 buckets => 5 consecutive diffs)
    for (k, &bp) in pattern.iter().take(6).enumerate() {
        let t = 1_200 + (16 + k as u64) * 1_000;
        fb.push(mk_basis_frame(t, bp));
        fc.push(mk_basis_frame(t, -bp));
    }

    let calib = mk_calib_cfg(300.0, 1_000, 5);
    let rep = calibrate_basis_portfolio_risk_from_frames(
        "W34-W40_m28_non_psd",
        &manifest,
        &[cfg.clone(), cfg.clone(), cfg],
        &[fa, fb, fc],
        &calib,
    )
    .expect("non-PSD pairwise matrix must be minimally shrunk to valid PSD");

    assert!(!rep.raw_corr_is_psd);
    assert!(
        rep.raw_corr_min_eigenvalue < -0.95,
        "expected strongly negative min_eig ~ -1.0, got {}",
        rep.raw_corr_min_eigenvalue
    );
    assert!(
        (rep.psd_shrinkage_alpha - 0.5).abs() < 1e-3,
        "minimal identity shrinkage for min_eig=-1 must be ~0.5, got {}",
        rep.psd_shrinkage_alpha
    );
    assert!(rep.corr_diagnostics.is_psd);
    assert!(rep.corr_diagnostics.min_eigenvalue >= -1e-12);

    // Prove minimality: slightly smaller alpha is strictly non-PSD!
    let slightly_less = (rep.psd_shrinkage_alpha - 1e-4).max(0.0);
    let raw_r = [[1.0, 1.0, 1.0], [1.0, 1.0, -1.0], [1.0, -1.0, 1.0]];
    let under_shrunk: Vec<Vec<f64>> = raw_r
        .iter()
        .enumerate()
        .map(|(i, row)| {
            row.iter()
                .enumerate()
                .map(|(j, &v)| {
                    if i == j {
                        1.0
                    } else {
                        (1.0 - slightly_less) * v
                    }
                })
                .collect()
        })
        .collect();
    assert!(
        !is_positive_semidefinite(&under_shrunk, 0.0).unwrap(),
        "alpha - 1e-4 must still be non-PSD"
    );

    // Calibrated request solves cleanly via allocate_basis_portfolio_caps and matches report.plan.
    let re_solved = allocate_basis_portfolio_caps(&rep.request).unwrap();
    assert_eq!(re_solved, rep.plan);
}
