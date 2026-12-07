use super::causality_tests::{base_same_kernel_cfg, mk_frame};
use super::*;
use crate::strategy::slow_band::SlowBandConfig;

#[test]
fn slow_band_config_defaults_to_none_and_deserializes_backward_compat() {
    let base = base_same_kernel_cfg(1_000, 62_000);
    assert!(base.slow_band.is_none());
    let encoded = serde_json::to_value(&base).expect("serialize BasisReplayConfig");
    let mut legacy = encoded.clone();
    if let Some(obj) = legacy.as_object_mut() {
        obj.remove("slow_band");
    }
    let decoded: BasisReplayConfig =
        serde_json::from_value(legacy).expect("legacy JSON without slow_band must deserialize");
    assert!(decoded.slow_band.is_none());
    assert!(decoded.validate().is_ok());
}

#[test]
fn slow_band_blocks_entries_during_warmup_without_cross_run_leakage() {
    let sb = SlowBandConfig {
        min_samples: 5,
        window_minutes: 60,
        min_kappa_per_min: 0.0,
        s_score_entry_min: 0.0,
        ..Default::default()
    };

    let mut cfg = base_same_kernel_cfg(1_000, 600_000);
    cfg.window.warmup_start_ms = 1_000;
    cfg.window.eval_start_ms = 1_000;
    cfg.window.eval_end_ms = 600_000;
    cfg.window.drain_end_ms = 600_000;
    cfg.core.persist_ms = 0;
    cfg.core.entry_bp = 5.0;
    cfg.core.max_entry_bp = 80.0;
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.primary_taker_fee_bps = 0.0;
    cfg.hedge_taker_fee_bps = 0.0;
    cfg.slow_band = Some(sb);
    assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());

    let warmup_frames = vec![
        mk_frame(1_000, "99.99", "100.01", "100.18", "100.20"),
        mk_frame(61_000, "99.99", "100.01", "100.18", "100.20"),
        mk_frame(121_000, "99.99", "100.01", "100.18", "100.20"),
        mk_frame(181_000, "99.99", "100.01", "100.18", "100.20"),
    ];
    // Legacy continuous replay must fail closed when slow_band is requested.
    assert!(run_continuous_basis_replay(&cfg, &warmup_frames).is_err());

    // During minutes 0..3 (< min_samples=5), wide entry opportunity must stay blocked by SlowBand warmup.
    let rep_warmup = run_same_kernel_basis_replay(&cfg, &warmup_frames).expect("warmup replay");
    assert_eq!(rep_warmup.entries_filled, 0);

    // Control without slow_band on identical frames enters immediately.
    let mut cfg_off = cfg.clone();
    cfg_off.slow_band = None;
    let rep_off = run_same_kernel_basis_replay(&cfg_off, &warmup_frames).expect("control replay");
    assert!(rep_off.entries_filled >= 1);

    // Separate second run starts with a fresh SlowBand state (zero cross-window leakage).
    let mut cfg_reset = cfg.clone();
    cfg_reset.slow_band.as_mut().expect("sb").min_samples = 10;
    let rep_reset =
        run_same_kernel_basis_replay(&cfg_reset, &warmup_frames).expect("isolated second replay");
    assert_eq!(rep_reset.entries_filled, 0);
}

#[test]
fn slow_band_allows_post_warmup_entry_and_exit_under_330ms_and_lighter_budget() {
    let sb = SlowBandConfig {
        min_samples: 15,
        window_minutes: 60,
        refresh_interval_ms: 60_000,
        min_regime_samples: 15,
        regime_bandwidth_quantile: 0.50,
        rth_fallback_band_bps: 4.0,
        min_kappa_per_min: 0.0,
        s_score_entry_min: 0.5,
        s_score_exit_max: 0.35,
        roundtrip_cost_bps: 0.0,
        ..Default::default()
    };
    let mut cfg = base_same_kernel_cfg(1_000, 1_300_000);
    cfg.window.warmup_start_ms = 1_000;
    cfg.window.eval_start_ms = 900_000;
    cfg.window.eval_end_ms = 1_260_000;
    cfg.window.drain_end_ms = 1_300_000;
    cfg.core.persist_ms = 0;
    cfg.core.entry_bp = 5.0;
    cfg.core.exit_bp = 0.0;
    cfg.core.max_entry_bp = 80.0;
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.execution_latency.hedge_order_delay_ms = 330;
    cfg.execution_latency.hedge_order_budget = Some(ReplayLegBudgetConfig::LighterStandard(
        LighterStandardLegBudgetConfig::default(),
    ));
    cfg.slow_band = Some(sb);
    assert!(cfg.validate().is_ok());

    let mut frames = Vec::new();
    // 16 stationary AR(1)-autocorrelated minute samples (b in (0, 1)) to fit valid OU & Leung-Li params.
    let h_bids = [
        "100.06", "100.05", "100.04", "100.02", "99.98", "99.95", "99.94", "99.95", "99.97",
        "99.99", "100.02", "100.04", "100.05", "100.04", "100.02", "100.00",
    ];
    for (m, hb) in h_bids.iter().enumerate() {
        let ts = 1_000 + (m as u64) * 60_000;
        let ha = format!("{:.2}", hb.parse::<f64>().unwrap() + 0.01);
        frames.push(mk_frame(ts, "99.99", "100.01", hb, &ha));
    }
    // Minute 16 (eval phase): wide +25bp dislocation -> post-warmup SlowBand allows entry.
    frames.push(mk_frame(961_000, "99.99", "100.00", "100.25", "100.26"));
    // Advance 400ms so 330ms hedge Leg 2 arrives & fills cleanly.
    frames.push(mk_frame(961_400, "99.99", "100.00", "100.25", "100.26"));
    // Revert with positive executable closing edge (+3bp >= exit_bp=0) -> clean exit + 330ms hedge.
    frames.push(mk_frame(1_020_000, "100.02", "100.03", "99.98", "99.99"));
    frames.push(mk_frame(1_020_400, "100.02", "100.03", "99.98", "99.99"));

    let rep = run_same_kernel_basis_replay(&cfg, &frames).expect("post-warmup replay");
    assert!(
        rep.entries_filled >= 1 && rep.exits_filled >= 1,
        "expected post-warmup entry and exit, got {rep:?}"
    );
    assert_eq!(rep.terminal_inv_primary, 0.0);
}
