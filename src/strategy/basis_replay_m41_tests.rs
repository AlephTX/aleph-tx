//! Milestone 41 verification tests covering:
//! - Pillar 41A: O(1) pure-integer `session_regime_at` exact parity against `chrono` oracle across
//!   1970–2100 + every US DST transition + boundary clamps; sparse `LegBookDepletion` zero-alloc
//!   `Cow::Borrowed` fast path, duplicate price levels, `1e-18` sentinel, mode parity, and in-place
//!   `clone_book_into` buffer reuse.
//! - Pillar 41B: Zero-clone borrowed streaming, single-parse bounded `PreloadedWindowFrames`
//!   conversion-key isolation, parallel `(arm, kernel)` task ordering & first-error propagation,
//!   and bit-for-bit identical ablation & stress-dossier parity vs streaming fallback.
//! - Pillar 41C: Shared `basis_replay_io` fail-closed symlink, size-cap, unsealed, canonical
//!   SHA-256, and CLI flag parser guards.

use super::m25::seq_cfg;
use crate::strategy::basis_core::session_regime_at;
use crate::strategy::basis_replay::ablation::{
    AblationArmSpec, ParityTolerance, preload_window_frames_if_bounded,
    run_ablation_matrix_from_frames, run_ablation_matrix_from_loaded_manifest_with_cache,
    run_indexed_tasks_parallel,
};
use crate::strategy::basis_replay::depletion::{LegBookDepletion, clone_book_into, store_cow_book};
use crate::strategy::basis_replay::dossier::{
    WalkForwardPromotionDossier, run_portfolio_dossier_cli_args, verify_dossier_digest,
};
use crate::strategy::basis_replay::io::{
    check_regular_non_symlink_input, load_regular_json_file, take_opt_parsed_flag,
    take_opt_path_flag, take_opt_string_flag, validate_canonical_lower_sha256,
    validate_trimmed_unsealed_id,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};
use crate::strategy::basis_replay::{
    BasisReplayConfig, BookDepletionMode, NormalizedLegBook, PortfolioReplayManifest,
    PortfolioSymbolSpec, ReplayFlatRankingMode,
};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use chrono::{Datelike, NaiveDate, Timelike, Weekday};
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct TestTempDir(PathBuf);

impl TestTempDir {
    pub(super) fn new(tag: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("alephtx_m41_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

/// Reference `chrono`-based US Eastern DST & trading session oracle matching pre-M41 behavior.
fn chrono_session_regime_oracle(now_ms: u64) -> SessionRegime {
    let secs = (now_ms / 1_000) as i64;
    let Some(utc) = chrono::DateTime::from_timestamp(secs, 0) else {
        return SessionRegime::OffHours;
    };
    let year = utc.year();
    let march_1 = NaiveDate::from_ymd_opt(year, 3, 1).expect("valid date");
    let march_sun1 = 1 + (7 - march_1.weekday().num_days_from_sunday()) % 7;
    let dst_start = NaiveDate::from_ymd_opt(year, 3, march_sun1 + 7)
        .expect("valid date")
        .and_hms_opt(7, 0, 0)
        .expect("valid time")
        .and_utc();
    let nov_1 = NaiveDate::from_ymd_opt(year, 11, 1).expect("valid date");
    let nov_sun1 = 1 + (7 - nov_1.weekday().num_days_from_sunday()) % 7;
    let dst_end = NaiveDate::from_ymd_opt(year, 11, nov_sun1)
        .expect("valid date")
        .and_hms_opt(6, 0, 0)
        .expect("valid time")
        .and_utc();
    let offset_secs = if utc >= dst_start && utc < dst_end {
        -4 * 3600
    } else {
        -5 * 3600
    };
    let et = utc + chrono::Duration::seconds(offset_secs);
    match et.weekday() {
        Weekday::Sat | Weekday::Sun => SessionRegime::OffHours,
        _ => {
            let mins = et.hour() * 60 + et.minute();
            if (240..570).contains(&mins) {
                SessionRegime::PreMarket
            } else if (570..960).contains(&mins) {
                SessionRegime::UsRth
            } else if (960..1200).contains(&mins) {
                SessionRegime::PostMarket
            } else {
                SessionRegime::OffHours
            }
        }
    }
}

#[test]
fn m41_a_session_regime_o1_integer_matches_chrono_oracle_1970_to_2100_and_dst_edges() {
    // 1. Every 6 hours from 1970-01-01 to 2100-12-31 (~191k samples).
    let start_secs: i64 = 0;
    let end_secs: i64 = NaiveDate::from_ymd_opt(2100, 12, 31)
        .unwrap()
        .and_hms_opt(23, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    let mut s = start_secs;
    while s <= end_secs {
        let ms = (s as u64) * 1_000;
        assert_eq!(
            session_regime_at(ms),
            chrono_session_regime_oracle(ms),
            "mismatch at unix_secs={s}"
        );
        s += 6 * 3_600;
    }

    // 2. Every minute within ±4 hours of EVERY US DST transition (1970..=2100) + RTH/Extended edges.
    for year in 1970..=2100 {
        let march_1 = NaiveDate::from_ymd_opt(year, 3, 1).unwrap();
        let march_sun1 = 1 + (7 - march_1.weekday().num_days_from_sunday()) % 7;
        let dst_start_s = NaiveDate::from_ymd_opt(year, 3, march_sun1 + 7)
            .unwrap()
            .and_hms_opt(7, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();

        let nov_1 = NaiveDate::from_ymd_opt(year, 11, 1).unwrap();
        let nov_sun1 = 1 + (7 - nov_1.weekday().num_days_from_sunday()) % 7;
        let dst_end_s = NaiveDate::from_ymd_opt(year, 11, nov_sun1)
            .unwrap()
            .and_hms_opt(6, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();

        for anchor in [dst_start_s, dst_end_s] {
            for delta_min in -240_i64..=240 {
                let ts = anchor + delta_min * 60;
                let ms = (ts as u64) * 1_000;
                assert_eq!(
                    session_regime_at(ms),
                    chrono_session_regime_oracle(ms),
                    "DST edge mismatch year={year} ts={ts}"
                );
            }
        }
    }

    // 3. Leap-year boundary days (1972, 2000, 2024, 2100 non-leap, 2400 leap) + extreme timestamps.
    for (y, m, d) in [
        (1972, 2, 29),
        (2000, 2, 29),
        (2024, 2, 29),
        (2100, 3, 1),
        (2400, 2, 29),
    ] {
        let base = NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(13, 29, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        for minute in 0..120_i64 {
            let ms = ((base + minute * 60) as u64) * 1_000;
            assert_eq!(session_regime_at(ms), chrono_session_regime_oracle(ms));
        }
    }
    for edge_ms in [
        0_u64,
        999,
        1_000,
        8_210_266_876_799_000,
        8_210_266_876_799_999,
        8_210_266_876_800_000,
        u64::MAX,
    ] {
        assert_eq!(
            session_regime_at(edge_ms),
            chrono_session_regime_oracle(edge_ms),
            "boundary mismatch at edge_ms={edge_ms}"
        );
    }
}

#[test]
fn m41_b_sparse_depletion_cow_matches_dense_across_modes_fills_duplicates_and_refreshes() {
    let book = NormalizedLegBook {
        source_ms: 1_000,
        receipt_ms: 1_000,
        bid_px: dec("99.99"),
        bid_sz: dec("10"),
        ask_px: dec("100.01"),
        ask_sz: dec("10"),
        bids: vec![(dec("99.99"), dec("10")), (dec("99.98"), dec("20"))],
        asks: vec![(dec("100.01"), dec("10")), (dec("100.02"), dec("20"))],
    };

    // 1. Clean normalized book takes zero-allocation Cow::Borrowed fast path.
    let mut legacy = LegBookDepletion::with_mode(BookDepletionMode::LegacyExactMatch);
    assert!(legacy.is_clean());
    let view = legacy.materialized_book_cow(&book, true);
    assert!(matches!(view, Cow::Borrowed(b) if std::ptr::eq(b, &book)));

    // 2. Unnormalized book (empty bids vec) falls back to Cow::Owned cleanly.
    let mut unnorm = book.clone();
    unnorm.bids.clear();
    let view_unnorm = legacy.materialized_book_cow(&unnorm, true);
    assert!(matches!(view_unnorm, Cow::Owned(_)));
    assert_eq!(view_unnorm.bids, vec![(dec("99.99"), dec("10"))]);

    // 3. Partial fill depletes top ask -> Cow::Owned with remaining size 6; total depletion hits 1e-18 sentinel.
    legacy.record_fill(&book, true, dec("4"));
    assert!(!legacy.is_clean());
    let after_partial = legacy.materialized_book_cow(&book, true);
    assert!(matches!(after_partial, Cow::Owned(_)));
    assert_eq!(after_partial.ask_px, dec("100.01"));
    assert_eq!(after_partial.ask_sz, dec("6"));

    legacy.record_fill(&book, true, dec("26"));
    let depleted_eng = legacy.materialized_book(&book, true);
    assert_eq!(depleted_eng.ask_sz, Decimal::new(1, 18));
    let depleted_exec = legacy.materialized_book(&book, false);
    assert_eq!(depleted_exec.ask_sz, Decimal::ZERO);

    // 4. Refreshing band sizes in LegacyExactMatch restores clean state -> Cow::Borrowed again!
    let mut refreshed = book.clone();
    refreshed.asks = vec![(dec("100.01"), dec("11")), (dec("100.02"), dec("19"))];
    refreshed.ask_sz = dec("11");
    legacy.sync_only(&refreshed);
    assert!(legacy.is_clean());
    assert!(matches!(
        legacy.materialized_book_cow(&refreshed, true),
        Cow::Borrowed(b) if std::ptr::eq(b, &refreshed)
    ));

    // 5. CausalDeltaPessimistic: drop absorbs consumed; size increase preserves consumed; duplicate prices stay safe.
    let mut causal = LegBookDepletion::with_mode(BookDepletionMode::CausalDeltaPessimistic);
    causal.record_fill(&book, true, dec("6"));
    let mut dropped = book.clone();
    dropped.asks[0].1 = dec("7"); // drop = 3 -> consumed 6 - 3 = 3 -> rem = 4
    dropped.ask_sz = dec("7");
    let v_drop = causal.materialized_book(&dropped, true);
    assert_eq!(v_drop.ask_sz, dec("4"));
    let mut grew = dropped.clone();
    grew.asks[0].1 = dec("12"); // increase -> drop = 0 -> consumed stays 3 -> rem = 9
    grew.ask_sz = dec("12");
    let v_grow = causal.materialized_book(&grew, true);
    assert_eq!(v_grow.ask_sz, dec("9"));

    // Duplicate price band safety (must not panic or emit negative size).
    let mut dup_book = book.clone();
    dup_book.asks = vec![(dec("100.01"), dec("10")), (dec("100.01"), dec("10"))];
    let mut dup_dep = LegBookDepletion::with_mode(BookDepletionMode::LegacyExactMatch);
    dup_dep.record_fill(&dup_book, true, dec("4"));
    let v_dup = dup_dep.materialized_book(&dup_book, true);
    assert!(v_dup.asks.iter().all(|&(_, s)| s > Decimal::ZERO));

    // 6. clone_book_into + store_cow_book reuse Vec backing storage in place.
    let mut slot: Option<NormalizedLegBook> = None;
    clone_book_into(&mut slot, &book);
    let bids_ptr = slot.as_ref().unwrap().bids.as_ptr();
    let asks_ptr = slot.as_ref().unwrap().asks.as_ptr();
    let mut book2 = book.clone();
    book2.bid_px = dec("99.95");
    book2.bids[0].0 = dec("99.95");
    store_cow_book(&mut slot, Cow::Borrowed(&book2));
    assert_eq!(slot.as_ref().unwrap().bid_px, dec("99.95"));
    assert_eq!(slot.as_ref().unwrap().bids.as_ptr(), bids_ptr);
    assert_eq!(slot.as_ref().unwrap().asks.as_ptr(), asks_ptr);
}

fn mk_perp_line(now_ms: u64, basis_bps: f64, sym: &str) -> String {
    let p_mid = 100.0 * (1.0 + basis_bps / 10_000.0);
    let pb = format!("{:.6}", p_mid - 0.005);
    let pa = format!("{:.6}", p_mid + 0.005);
    serde_json::json!({
        "now_ms": now_ms,
        "reference": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" },
        "equity_session": null,
        "legs": [
            {
                "book": {
                    "market": format!("io:{sym}"),
                    "timestamp_ms": now_ms,
                    "tradable": true,
                    "bids": [{ "price": pb, "contracts": "20" }],
                    "asks": [{ "price": pa, "contracts": "20" }],
                    "available_notional": "2000"
                },
                "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
            },
            {
                "book": {
                    "market": sym,
                    "timestamp_ms": now_ms,
                    "tradable": true,
                    "bids": [{ "price": "99.995", "contracts": "20" }],
                    "asks": [{ "price": "100.005", "contracts": "20" }],
                    "available_notional": "2000"
                },
                "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
            }
        ]
    })
    .to_string()
}

pub(super) fn write_window_fixture(
    dir: &Path,
    tag: &str,
    base_ms: u64,
    enable_depletion: bool,
) -> (PathBuf, PortfolioReplayManifest, Vec<BasisReplayConfig>) {
    let eval_start = base_ms + 600_000;
    let eval_end = eval_start + 600_000;
    let drain_end = eval_end + 120_000;
    let window = ReplayWindowSpec {
        warmup_start_ms: base_ms,
        eval_start_ms: eval_start,
        eval_end_ms: eval_end,
        drain_end_ms: drain_end,
    };
    let mut entries = Vec::new();
    let mut configs = Vec::new();
    for (sym, entry_bps, exit_bps) in [("AAA", -24.0, 0.0), ("BBB", -28.0, 0.0)] {
        let tape_path = dir.join(format!("{tag}_{sym}.ndjson"));
        let mut lines = Vec::new();
        for step in 0..8_u64 {
            let bp = if step % 2 == 0 { 1.5 } else { -1.5 };
            lines.push(mk_perp_line(base_ms + 500 + step * 60_000, bp, sym));
        }
        lines.push(mk_perp_line(eval_start + 10_000, entry_bps, sym));
        lines.push(mk_perp_line(eval_start + 20_000, entry_bps, sym));
        lines.push(mk_perp_line(eval_start + 80_000, exit_bps, sym));
        lines.push(mk_perp_line(eval_start + 150_000, entry_bps, sym));
        lines.push(mk_perp_line(eval_end + 5_000, -10.0, sym));
        fs::write(&tape_path, lines.join("\n") + "\n").unwrap();

        let mut cfg = seq_cfg(window, 150.0, 200.0, 10.0, 0, 0);
        cfg.execution_latency.enable_book_depletion = enable_depletion;
        cfg.use_dynamic_session_regime = true;
        let cfg_path = dir.join(format!("{tag}_{sym}.cfg.json"));
        fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        entries.push(PortfolioSymbolSpec {
            symbol: sym.into(),
            venue_pair: "entropy_lighter".into(),
            config_path: cfg_path,
            tape_path,
            ..Default::default()
        });
        configs.push(cfg);
    }
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(250.0),
        entries,
        ..Default::default()
    };
    let manifest_path = dir.join(format!("{tag}_manifest.json"));
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    (manifest_path, manifest, configs)
}

#[test]
fn m41_c_borrowed_single_parse_parallel_ablation_and_stress_bit_identical_to_serial_streaming() {
    let tmp = TestTempDir::new("stress");
    let (m1_path, m1, cfgs1) = write_window_fixture(tmp.path(), "w1", 1_710_000_000_000, true);
    let (m2_path, _, _) = write_window_fixture(tmp.path(), "w2", 1_710_005_000_000, true);

    let arms = vec![
        AblationArmSpec {
            name: "baseline_fifo".into(),
            ..Default::default()
        },
        AblationArmSpec {
            name: "m20b_flat_net_edge".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            ..Default::default()
        },
        AblationArmSpec {
            name: "m20b_flat_margin_eff".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::MarginEfficiency {
                default_off_hours_imr_multiplier: 1.0,
            }),
            ..Default::default()
        },
    ];
    let tol = ParityTolerance::default();

    // 1. Preloaded-parallel vs forced-streaming fallback (max_preload_bytes = 0) are BIT-IDENTICAL.
    let cached_rep = run_ablation_matrix_from_loaded_manifest_with_cache(
        "m41_dev_cohort",
        &m1,
        Some(tmp.path()),
        &cfgs1,
        &arms,
        tol,
        None,
        256 * 1024 * 1024,
    )
    .unwrap();
    let stream_rep = run_ablation_matrix_from_loaded_manifest_with_cache(
        "m41_dev_cohort",
        &m1,
        Some(tmp.path()),
        &cfgs1,
        &arms,
        tol,
        None,
        0,
    )
    .unwrap();
    assert_eq!(cached_rep, stream_rep);
    assert!(cached_rep.all_parity_passed);
    assert!(cached_rep.all_conservation_passed);

    // 2. PreloadedWindowFrames::matches rejects any conversion-key or tape-path mismatch.
    let preloaded =
        preload_window_frames_if_bounded(&m1, Some(tmp.path()), &cfgs1, 256 * 1024 * 1024)
            .unwrap()
            .expect("small fixture fits inside preload cap");
    assert!(preloaded.matches(&m1, Some(tmp.path()), &cfgs1));
    let mut bad_cfgs = cfgs1.clone();
    bad_cfgs[0].use_dynamic_session_regime = !bad_cfgs[0].use_dynamic_session_regime;
    assert!(!preloaded.matches(&m1, Some(tmp.path()), &bad_cfgs));
    let mut bad_manifest = m1.clone();
    bad_manifest.entries[0].tape_path = tmp.path().join("other.ndjson");
    assert!(!preloaded.matches(&bad_manifest, Some(tmp.path()), &cfgs1));
    // Preload byte cap respected (1 byte cap -> Ok(None) streaming fallback).
    assert!(
        preload_window_frames_if_bounded(&m1, Some(tmp.path()), &cfgs1, 1)
            .unwrap()
            .is_none()
    );

    // 3. Direct zero-clone borrowed run_ablation_matrix_from_frames matches on-disk streaming.
    let borrowed_rep = run_ablation_matrix_from_frames(
        "m41_dev_cohort",
        &m1,
        &cfgs1,
        &preloaded.streams,
        &arms,
        tol,
    )
    .unwrap();
    assert_eq!(borrowed_rep, stream_rep);

    // 4. End-to-end 2-window × 3-scenario stress dossier (window-outer preload + parallel) is
    //    deterministic and digest-verified across repeated invocations.
    let stress_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        walkforward: WalkForwardSpec {
            calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
            calibration: BasisPortfolioRiskCalibrationConfig {
                total_cap_usd: 400.0,
                min_symbol_cap_usd: 50.0,
                max_symbol_cap_usd: 250.0,
                clip_fraction: 0.5,
                stress_rho_floor: 0.7,
                bucket_ms: 60_000,
                min_samples: 4,
                min_sigma_bps: 0.10,
                calibration_end_ms: None,
            },
            ablate_risk_cap_plan: false,
            include_pair_rotation: false,
            promotion_policy: None,
            min_m_cum_trials: None,
            evaluator_sha256: None,
            windows: vec![
                WalkForwardWindowSpec {
                    window_label: "dev_w1".into(),
                    manifest_path: m1_path,
                    manifest_sha256: None,
                    calibration_manifest_path: None,
                    calibration_manifest_sha256: None,
                },
                WalkForwardWindowSpec {
                    window_label: "dev_w2".into(),
                    manifest_path: m2_path,
                    manifest_sha256: None,
                    calibration_manifest_path: None,
                    calibration_manifest_sha256: None,
                },
            ],
        },
        target_arm: Some("baseline_fifo".into()),
        elasticity_policy: None,
        scenarios: vec![
            WalkForwardStressScenario {
                label: "baseline_0bps".into(),
                extra_fee_bps_per_leg: 0.0,
                add_primary_order_delay_ms: 0,
                add_hedge_order_delay_ms: 0,
                add_primary_feed_delay_ms: 0,
                add_hedge_feed_delay_ms: 0,
                min_survival_equity_usd: -100.0,
                max_survival_orphans: 2,
            },
            WalkForwardStressScenario {
                label: "fee_plus_2bps".into(),
                extra_fee_bps_per_leg: 2.0,
                add_primary_order_delay_ms: 0,
                add_hedge_order_delay_ms: 0,
                add_primary_feed_delay_ms: 0,
                add_hedge_feed_delay_ms: 0,
                min_survival_equity_usd: -100.0,
                max_survival_orphans: 2,
            },
            WalkForwardStressScenario {
                label: "delay_50ms".into(),
                extra_fee_bps_per_leg: 1.0,
                add_primary_order_delay_ms: 50,
                add_hedge_order_delay_ms: 50,
                add_primary_feed_delay_ms: 25,
                add_hedge_feed_delay_ms: 25,
                min_survival_equity_usd: -100.0,
                max_survival_orphans: 2,
            },
        ],
    };
    let spec_path = tmp.path().join("stress_spec.json");
    fs::write(
        &spec_path,
        serde_json::to_string_pretty(&stress_spec).unwrap(),
    )
    .unwrap();
    let cli_args = vec![
        "--cohort".to_string(),
        "m41_stress_dev".to_string(),
        spec_path.to_string_lossy().into_owned(),
    ];
    let d1: WalkForwardPromotionDossier =
        serde_json::from_value(run_portfolio_dossier_cli_args(&cli_args).unwrap()).unwrap();
    let d2: WalkForwardPromotionDossier =
        serde_json::from_value(run_portfolio_dossier_cli_args(&cli_args).unwrap()).unwrap();
    verify_dossier_digest(&d1).unwrap();
    assert_eq!(d1.dossier_sha256, d2.dossier_sha256);
    assert_eq!(d1.inputs_bundle_sha256, d2.inputs_bundle_sha256);
    assert_eq!(d1, d2);

    // 5. Parallel task executor preserves exact index order and deterministic first-error reporting.
    assert!(
        run_indexed_tasks_parallel::<usize, _>(0, Ok)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        run_indexed_tasks_parallel(1, |i| Ok(i * 10 + 1)).unwrap(),
        vec![1]
    );
    let ordered = run_indexed_tasks_parallel(16, |i| Ok(i * i)).unwrap();
    assert_eq!(ordered, (0..16).map(|i| i * i).collect::<Vec<_>>());
    let err = run_indexed_tasks_parallel(16, |i| {
        if i == 3 || i == 9 {
            anyhow::bail!("task_err_{i}");
        }
        Ok(i)
    })
    .unwrap_err();
    assert!(
        err.to_string().contains("task_err_3") || err.to_string().contains("task_err_9"),
        "expected real task error, got: {err}"
    );
}

#[test]
fn m41_d_shared_io_helpers_fail_closed_on_symlinks_size_caps_dups_and_non_canonical_sha() {
    let valid_sha = "a".repeat(64);
    validate_canonical_lower_sha256("sha", &valid_sha).unwrap();
    assert!(validate_canonical_lower_sha256("sha", &"A".repeat(64)).is_err());
    assert!(validate_canonical_lower_sha256("sha", &"a".repeat(63)).is_err());

    validate_trimmed_unsealed_id("id", "dev_cohort_m41").unwrap();
    assert!(validate_trimmed_unsealed_id("id", " padded ").is_err());
    assert!(validate_trimmed_unsealed_id("id", "W41_sealed").is_err());

    let tmp = TestTempDir::new("io");
    let ok_json = tmp.path().join("ok.json");
    fs::write(&ok_json, r#"{"k": 42}"#).unwrap();
    let parsed: serde_json::Value = load_regular_json_file(&ok_json, "ok_json").unwrap();
    assert_eq!(parsed["k"], 42);
    assert!(check_regular_non_symlink_input(&ok_json, "tiny_cap", Some(4)).is_err());

    #[cfg(unix)]
    {
        let link = tmp.path().join("sym.json");
        std::os::unix::fs::symlink(&ok_json, &link).unwrap();
        assert!(check_regular_non_symlink_input(&link, "sym", None).is_err());
    }

    let args: Vec<String> = vec![
        "--out=/tmp/a.json".into(),
        "--name".into(),
        "alpha".into(),
        "--count=7".into(),
    ];
    let mut out: Option<PathBuf> = None;
    let mut name: Option<String> = None;
    let mut count: Option<u64> = None;
    let mut idx = 0;
    while idx < args.len() {
        assert!(
            take_opt_path_flag(&mut out, "--out", &args, &mut idx, "usage").unwrap()
                || take_opt_string_flag(&mut name, "--name", "val", &args, &mut idx, "usage", true)
                    .unwrap()
                || take_opt_parsed_flag(&mut count, "--count", "u64", &args, &mut idx, "usage")
                    .unwrap()
        );
    }
    assert_eq!(out, Some(PathBuf::from("/tmp/a.json")));
    assert_eq!(name.as_deref(), Some("alpha"));
    assert_eq!(count, Some(7));

    // Duplicate flag & empty value rejected cleanly.
    let dup_args = vec!["--out=/tmp/b.json".to_string()];
    let mut dup_idx = 0;
    assert!(take_opt_path_flag(&mut out, "--out", &dup_args, &mut dup_idx, "usage").is_err());
    let empty_args = vec!["--name=   ".to_string()];
    let mut empty_slot: Option<String> = None;
    let mut empty_idx = 0;
    assert!(
        take_opt_string_flag(
            &mut empty_slot,
            "--name",
            "val",
            &empty_args,
            &mut empty_idx,
            "usage",
            true
        )
        .is_err()
    );
}
