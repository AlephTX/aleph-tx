//! Track 01 live quoting hot-path zero-allocation gate covering `QuotePipeline`
//! (GLFT + Markov Microprice + `CausalRealizedVolEstimator` + `HybridExitController` +
//! `WalletToxicityMonitor` + `MarkoutShield` + `LeadLag` + `FundingBias` + `VolMomentumDefense`)
//! and `RegimeDynamicKappaCalibrator::update_and_calibrate_ref` across cache hits, periodic
//! recalibrations, and `Calm <-> HighVol` regime transitions (`Milestone 45A`).

use super::ScopedThreadAllocCounter;
use aleph_tx::strategy::glft::{
    GlftParams, RegimeDynamicKappaCalibrator, RegimeFillWindow, RegimeKappaConfig,
    ShallowFillObservation,
};
use aleph_tx::strategy::hybrid_exit::HybridExitConfig;
use aleph_tx::strategy::microprice::{
    MarkovBookObservation, MarkovMicropriceConfig, MarkovMicropriceTable,
};
use aleph_tx::strategy::quote_pipeline::{
    ExternalLeaderSignal, FundingBiasConfig, GenericInventoryState, GenericMarketState,
    InventoryClipConfig, LeadLagConfig, MarkoutShieldConfig, QuotePipeline, QuotePipelineConfig,
    StrategyMode, VolatilityMomentumDefenseConfig,
};
use aleph_tx::strategy::wallet_toxicity::WalletToxicityConfig;
use std::hint::black_box;

fn build_microprice_table() -> MarkovMicropriceTable {
    let mut obs = Vec::with_capacity(40);
    let mut mid = 100.05_f64;
    let tick = 0.1_f64;
    for step in 0..40_u64 {
        let bid_px = ((mid - 0.5 * tick) / tick).round() * tick;
        let (bid_sz, ask_sz) = match step % 4 {
            0 | 1 => (9.0, 1.0),
            2 => (5.0, 5.0),
            _ => (1.0, 9.0),
        };
        obs.push(MarkovBookObservation {
            timestamp_ms: 1_000 + step * 50,
            bid_px,
            ask_px: bid_px + tick,
            bid_sz,
            ask_sz,
            tick_size: tick,
        });
        if step % 4 == 1 {
            mid += tick;
        } else if step % 4 == 3 {
            mid -= tick;
        }
    }
    MarkovMicropriceTable::fit(
        &MarkovMicropriceConfig {
            imbalance_buckets: 2,
            spread_buckets: 1,
            ..MarkovMicropriceConfig::default()
        },
        &obs,
    )
    .expect("valid MarkovMicropriceTable")
}

fn build_balanced_kappa_windows(base_ms: u64) -> Vec<RegimeFillWindow> {
    let true_a = 2.98_f64;
    let true_k = 0.85_f64;
    let buckets = [
        (1_u32, 0.25_f64, 40_u64),
        (5, 0.75, 36),
        (15, 1.50, 32),
        (40, 2.50, 24),
        (70, 3.50, 16),
    ];
    (0_u64..4)
        .map(|w| RegimeFillWindow {
            start_ms: base_ms + w * 10_000,
            end_ms: base_ms + (w + 1) * 10_000,
            notional_volume_usd: 1_000.0,
            observations: buckets
                .iter()
                .map(|&(ticks, dist, cnt)| ShallowFillObservation {
                    distance_ticks: ticks,
                    distance_bps: dist,
                    arrival_rate_per_sec: true_a * (-true_k * dist).exp(),
                    sample_count: cnt,
                })
                .collect(),
        })
        .collect()
}

#[test]
fn quote_pipeline_and_regime_kappa_zero_alloc_hotpath() {
    let cfg = QuotePipelineConfig {
        mode: StrategyMode::NeutralMarketMaking,
        glft: GlftParams {
            gamma: 0.08,
            xi: 0.08,
            delta_qty: 1.0,
            intensity_a: 2.98,
            decay_k: 0.85,
            sigma_bps_per_sqrt_s: 1.335,
            max_inventory_base: 10.0,
            inventory_skew_scale: 1.0,
            fee_floor_bps: 0.40,
            max_half_spread_bps: 50.0,
        },
        wallet_toxicity: WalletToxicityConfig::default(),
        hybrid_exit: HybridExitConfig::default(),
        lead_lag: LeadLagConfig {
            enabled: true,
            ..LeadLagConfig::default()
        },
        markout_shield: MarkoutShieldConfig::default(),
        funding_bias: FundingBiasConfig {
            enabled: true,
            ..FundingBiasConfig::default()
        },
        inventory_clip: InventoryClipConfig {
            enabled: true,
            ..InventoryClipConfig::default()
        },
        vol_momentum_defense: VolatilityMomentumDefenseConfig {
            enabled: true,
            ..VolatilityMomentumDefenseConfig::default()
        },
        max_oracle_divergence_bps: 25.0,
        base_order_qty: 2.0,
    };
    let mut pipe = QuotePipeline::new(cfg, Some(build_microprice_table())).expect("QuotePipeline");
    let mut calibrator =
        RegimeDynamicKappaCalibrator::new(RegimeKappaConfig::default()).expect("calibrator");

    let win_base_ms = 100_000_u64;
    let windows = build_balanced_kappa_windows(win_base_ms);
    let warm_start_ms = win_base_ms + 40_000;

    // Warm up rolling realized-vol ring buffer and calibrator scratch buffers.
    for w in 0_u64..65 {
        let now_ms = warm_start_ms + w * 50;
        let market = GenericMarketState {
            now_ms,
            bid_px: 100.0 + ((w % 3) as f64) * 0.01,
            ask_px: 100.1 + ((w % 3) as f64) * 0.01,
            bid_sz: 6.0,
            ask_sz: 4.0,
            tick_size: 0.1,
            momentum_3s_bps: 0.4,
            oracle_px: Some(100.05 + ((w % 3) as f64) * 0.01),
            funding_rate_bps_per_hour: Some(0.25),
            exit_queue_ahead_base: None,
            realized_vol_bps_per_sqrt_s: None,
        };
        let inv = GenericInventoryState {
            signed_inventory_base: 0.0,
            avg_entry_price: 0.0,
            entry_opened_at_ms: None,
            dust_base: 1e-6,
            daily_loss_risk_scale: 1.0,
        };
        let _ = pipe.evaluate(&market, &inv).expect("warmup evaluate");
    }
    let warm_cal = calibrator
        .update_and_calibrate_ref(warm_start_ms + 65 * 50, 1.0, &windows)
        .expect("warmup calibrate");
    assert!(warm_cal.stability_gate_passed);

    let steady_base_ms = warm_start_ms + 66 * 50;
    let mut saw_calm = false;
    let mut saw_high_vol = false;
    let counter = ScopedThreadAllocCounter::enter();
    for step in 1_u64..=10_000 {
        let now_ms = steady_base_ms + step * 50;
        let jitter = ((step % 5) as f64) * 0.01;
        let market = GenericMarketState {
            now_ms,
            bid_px: 100.0 + jitter,
            ask_px: 100.1 + jitter,
            bid_sz: 5.0 + (step % 4) as f64,
            ask_sz: 5.0 + ((step + 2) % 4) as f64,
            tick_size: 0.1,
            momentum_3s_bps: ((step % 7) as f64 - 3.0) * 0.25,
            oracle_px: Some(100.05 + jitter),
            funding_rate_bps_per_hour: Some(0.15),
            exit_queue_ahead_base: None,
            realized_vol_bps_per_sqrt_s: None,
        };
        let carrying = step % 3 == 0;
        let inv = GenericInventoryState {
            signed_inventory_base: if carrying { 1.5 } else { 0.0 },
            avg_entry_price: if carrying { 100.02 } else { 0.0 },
            entry_opened_at_ms: carrying.then_some(steady_base_ms),
            dust_base: 1e-6,
            daily_loss_risk_scale: 1.0,
        };
        let leader = ExternalLeaderSignal {
            leader_venue_id: 1,
            reference_mid_px: 100.05 + jitter,
            leader_return_bps: ((step % 5) as f64 - 2.0) * 0.2,
            source_ms: now_ms - 10,
            receipt_ms: now_ms - 5,
        };
        let plan = pipe
            .evaluate_with_leader(&market, &inv, Some(&leader))
            .expect("steady evaluate");
        // Exercise both cache hits and periodic 5s recalibrations + Calm/HighVol hysteresis flips
        // (stays within the 600s window: 10,000 * 50ms = 500s < 600s).
        let sigma = if (step / 200) % 2 == 0 { 1.0 } else { 1.8 };
        let cal = calibrator
            .update_and_calibrate_ref(now_ms, sigma, &windows)
            .expect("steady calibrate");
        assert!(cal.stability_gate_passed);
        match cal.regime {
            aleph_tx::strategy::glft::VolRegime::Calm => saw_calm = true,
            aleph_tx::strategy::glft::VolRegime::HighVol => saw_high_vol = true,
        }
        black_box((plan, cal.fit.decay_k, cal.regime));
    }
    let allocs = counter.allocs();
    drop(counter);
    assert!(
        saw_calm && saw_high_vol,
        "must exercise both Calm and HighVol regimes"
    );
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations in 10,000 QuotePipeline + RegimeDynamicKappaCalibrator ticks, got {allocs}"
    );
}
