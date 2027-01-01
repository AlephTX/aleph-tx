use super::*;

fn m49_pipeline_cfg() -> QuotePipelineConfig {
    QuotePipelineConfig {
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
        lead_lag: LeadLagConfig::default(),
        markout_shield: MarkoutShieldConfig::default(),
        funding_bias: FundingBiasConfig::default(),
        inventory_clip: InventoryClipConfig::default(),
        vol_momentum_defense: VolatilityMomentumDefenseConfig::default(),
        max_oracle_divergence_bps: 50.0,
        base_order_qty: 1.0,
    }
}

fn m49_market(now_ms: u64, momentum_3s_bps: f64) -> GenericMarketState {
    GenericMarketState {
        now_ms,
        bid_px: 100.0,
        ask_px: 100.1,
        bid_sz: 5.0,
        ask_sz: 5.0,
        tick_size: 0.1,
        momentum_3s_bps,
        oracle_px: None,
        funding_rate_bps_per_hour: None,
        exit_queue_ahead_base: None,
        realized_vol_bps_per_sqrt_s: None,
    }
}

fn m49_flat() -> GenericInventoryState {
    GenericInventoryState {
        signed_inventory_base: 0.0,
        avg_entry_price: 0.0,
        entry_opened_at_ms: None,
        dust_base: 1e-6,
        daily_loss_risk_scale: 1.0,
    }
}

#[test]
fn quote_pipeline_lead_lag_shifts_fair_mid_vetoes_exposed_open_and_preserves_exits() {
    let mut cfg = m49_pipeline_cfg();
    cfg.lead_lag = LeadLagConfig {
        enabled: true,
        beta: 0.5,
        max_shift_bps: 10.0,
        veto_threshold_bps: 3.0,
        max_leader_age_ms: 250,
        max_leader_clock_skew_ms: 2_000,
        fail_closed_on_stale_leader: true,
        require_leader_signal: false,
    };
    let mut pipe = QuotePipeline::new(cfg.clone(), None).unwrap();
    let market = m49_market(10_200, 0.0);
    let flat = m49_flat();

    // Strong positive leader jump shifts fair mid (+10 bps clamped) and vetoes Ask open.
    let jump_up = ExternalLeaderSignal {
        leader_venue_id: 2,
        reference_mid_px: 100.30,
        leader_return_bps: 30.0,
        source_ms: 10_180,
        receipt_ms: 10_190,
    };
    let p_up = pipe
        .evaluate_with_leader(&market, &flat, Some(&jump_up))
        .unwrap();
    assert!(!p_up.leader_stale);
    assert!((p_up.lead_lag_shift_bps - 10.0).abs() < 1e-12);
    assert!((p_up.fair_mid - 100.05 * 1.001).abs() < 1e-9);
    assert!(!p_up.leader_vetoed_bid);
    assert!(p_up.leader_vetoed_ask);
    assert!(p_up.bid_open.is_some());
    assert!(p_up.ask_open.is_none());

    // Strong negative leader drop while short preserves reduce-only BUY exit while vetoing Bid open.
    let short_inv = GenericInventoryState {
        signed_inventory_base: -2.0,
        avg_entry_price: 100.05,
        entry_opened_at_ms: Some(9_000),
        dust_base: 1e-6,
        daily_loss_risk_scale: 1.0,
    };
    let drop_dn = ExternalLeaderSignal {
        leader_venue_id: 2,
        reference_mid_px: 99.95,
        leader_return_bps: -5.0,
        source_ms: 10_180,
        receipt_ms: 10_190,
    };
    let p_dn = pipe
        .evaluate_with_leader(&market, &short_inv, Some(&drop_dn))
        .unwrap();
    assert!(p_dn.leader_vetoed_bid);
    assert!(p_dn.bid_open.is_none());
    assert!(matches!(
        p_dn.exit_directive,
        ExitDirective::PassiveReduce(slot) if slot.reduce_only && slot.is_buy
    ));

    // Stale leader signal (age 300ms > 250ms) fails closed on opening quotes while preserving exits.
    let stale = ExternalLeaderSignal {
        leader_venue_id: 2,
        reference_mid_px: 100.30,
        leader_return_bps: 30.0,
        source_ms: 9_890,
        receipt_ms: 9_900,
    };
    let p_stale = pipe
        .evaluate_with_leader(&market, &short_inv, Some(&stale))
        .unwrap();
    assert!(p_stale.leader_stale);
    assert_eq!(p_stale.lead_lag_shift_bps, 0.0);
    assert!(!p_stale.leader_vetoed_bid && !p_stale.leader_vetoed_ask);
    assert!(p_stale.bid_open.is_none() && p_stale.ask_open.is_none());
    assert!(matches!(
        p_stale.exit_directive,
        ExitDirective::PassiveReduce(slot) if slot.reduce_only && slot.is_buy
    ));

    // Full SHM disconnect (`leader = None`) AFTER seeing a leader signal MUST stay fail-closed!
    let p_disc = pipe
        .evaluate_with_leader(&market, &short_inv, None)
        .unwrap();
    assert!(p_disc.leader_stale);
    assert!(p_disc.bid_open.is_none() && p_disc.ask_open.is_none());
    assert!(matches!(
        p_disc.exit_directive,
        ExitDirective::PassiveReduce(slot) if slot.reduce_only && slot.is_buy
    ));

    // Explicit opt-out (`fail_closed_on_stale_leader = false`) keeps legacy open quoting on stale.
    let mut legacy_cfg = cfg.clone();
    legacy_cfg.lead_lag.fail_closed_on_stale_leader = false;
    let mut legacy_pipe = QuotePipeline::new(legacy_cfg, None).unwrap();
    let p_leg = legacy_pipe
        .evaluate_with_leader(&market, &flat, Some(&stale))
        .unwrap();
    assert!(p_leg.leader_stale);
    assert!(p_leg.bid_open.is_some() && p_leg.ask_open.is_some());

    // `require_leader_signal = true` fails closed from Tick 0 before packet 1 arrives.
    let mut strict_cfg = cfg.clone();
    strict_cfg.lead_lag.require_leader_signal = true;
    let mut strict_pipe = QuotePipeline::new(strict_cfg, None).unwrap();
    let p_cold = strict_pipe
        .evaluate_with_leader(&market, &flat, None)
        .unwrap();
    assert!(p_cold.leader_stale);
    assert!(p_cold.bid_open.is_none() && p_cold.ask_open.is_none());

    // Future receipt_ms or non-finite leader return fails closed atomically without mutating latch.
    let mut fresh_pipe = QuotePipeline::new(cfg.clone(), None).unwrap();
    let future_sig = ExternalLeaderSignal {
        leader_venue_id: 2,
        reference_mid_px: 100.30,
        leader_return_bps: 10.0,
        source_ms: 10_200,
        receipt_ms: 10_201,
    };
    assert!(
        fresh_pipe
            .evaluate_with_leader(&market, &short_inv, Some(&future_sig))
            .is_err()
    );
    let mut nan_sig = jump_up;
    nan_sig.leader_return_bps = f64::NAN;
    assert!(
        fresh_pipe
            .evaluate_with_leader(&market, &short_inv, Some(&nan_sig))
            .is_err()
    );
    // Failed calls must NOT latch `saw_leader_signal`.
    let p_after_err = fresh_pipe
        .evaluate_with_leader(&market, &flat, None)
        .unwrap();
    assert!(!p_after_err.leader_stale);
    assert!(p_after_err.bid_open.is_some() && p_after_err.ask_open.is_some());

    let invalid_shift = LeadLagConfig {
        max_shift_bps: 10_000.0,
        ..LeadLagConfig::default()
    };
    assert!(invalid_shift.validate().is_err());
}

#[test]
fn quote_pipeline_non_stacking_directional_shift_envelope_prevents_double_counting() {
    let mut cfg = m49_pipeline_cfg();
    cfg.lead_lag = LeadLagConfig {
        enabled: true,
        beta: 0.5,
        max_shift_bps: 15.0,
        veto_threshold_bps: 50.0,
        ..LeadLagConfig::default()
    };
    cfg.vol_momentum_defense = VolatilityMomentumDefenseConfig {
        enabled: true,
        momentum_skew_beta: 0.25,
        max_momentum_shift_bps: 10.0,
        momentum_veto_bps: 50.0,
        ..VolatilityMomentumDefenseConfig::default()
    };
    let mut pipe = QuotePipeline::new(cfg.clone(), None).unwrap();
    let flat = m49_flat();

    // Same-sign collinear move: lead=+5 bps (10*0.5), mom=+2.5 bps (10*0.25) -> dominant +5 bps, NOT +7.5!
    let up_sig = ExternalLeaderSignal {
        leader_venue_id: 2,
        reference_mid_px: 100.15,
        leader_return_bps: 10.0,
        source_ms: 10_190,
        receipt_ms: 10_195,
    };
    let p_same = pipe
        .evaluate_with_leader(&m49_market(10_200, 10.0), &flat, Some(&up_sig))
        .unwrap();
    assert!((p_same.fair_mid - 100.05 * (1.0 + 5.0 / 10_000.0)).abs() < 1e-9);

    // Opposite-sign signals offset naturally: lead=+5 bps, mom=-2.5 bps -> net +2.5 bps.
    let p_opp = pipe
        .evaluate_with_leader(&m49_market(10_210, -10.0), &flat, Some(&up_sig))
        .unwrap();
    assert!((p_opp.fair_mid - 100.05 * (1.0 + 2.5 / 10_000.0)).abs() < 1e-9);
}
