use super::test_support::{dec, test_cfg, test_spec};
use super::*;
use crate::daily_loss::DailyLossGuard;
use crate::runtime::pair_basis_portfolio::{PairPortfolioConfig, PortfolioFlatRankingMode};
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{LegRole, VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::{
    BasisCoreBooksInput, BasisCoreEngine, BasisMarketContext, BasisSessionBandParams,
    BasisSessionBandsConfig,
};
use crate::strategy::kalman_basis::{KalmanBasisConfig, SessionRegime};
use crate::strategy::pair_basis::exec::metrics::{
    PassiveExitEval, is_passive_exit_arrival_latency_gated, should_use_passive_leg1_exit_at_latency,
};
use rust_decimal::Decimal;

fn l2(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook {
        source_ms: ts,
        receipt_ms: ts,
        bid_px: dec(bid),
        bid_sz: dec("10"),
        ask_px: dec(ask),
        ask_sz: dec("10"),
        bids: vec![(dec(bid), dec("10"))],
        asks: vec![(dec(ask), dec("10"))],
    }
}

fn arcus_xyz_cfg() -> PairBasisConfig {
    let mut cfg = test_cfg(
        "m50_arc_xyz",
        VenueMarketSpec {
            venue: VenueKind::Arcus,
            market: "WDC-USD".into(),
            asset_class: "equity".into(),
            tier: "default".into(),
            settlement_currency: Some("USDG".into()),
            maker_fee_bps: 0.0,
            taker_fee_bps: 2.25,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: dec("0.01"),
            min_order_size: dec("0.01"),
            min_order_notional_usd: 5.0,
            shm_symbol_id: None,
            shm_exchange_id: None,
        },
        VenueMarketSpec {
            venue: VenueKind::TradeXyz,
            market: "xyz:WDC".into(),
            asset_class: "equity".into(),
            tier: "growth_mode".into(),
            settlement_currency: Some("USDC".into()),
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: dec("0.01"),
            min_order_size: dec("0.01"),
            min_order_notional_usd: 10.0,
            shm_symbol_id: None,
            shm_exchange_id: None,
        },
    );
    cfg.first_leg_override = Some(LegRole::Hedge);
    cfg.slippage_bps = 8.0;
    cfg.orphan_unwind_slippage_bps = 25.0;
    cfg.leg1_edge_bounded_min_net_bps = Some(1.0);
    cfg.leg2_entry_slip_reserve_bps = Some(2.0);
    cfg
}

#[test]
fn m50_post_leg1_floor_allows_negative_rescue_and_eliminates_stale_fallback_cliff() {
    let mut cfg = arcus_xyz_cfg();
    // Validation bounds: [-50, 50].
    for bad in [f64::NAN, -50.1, 50.1] {
        cfg.post_leg1_min_roundtrip_net_bps = Some(bad);
        assert!(
            cfg.validate().is_err(),
            "expected validation failure for {bad}"
        );
    }
    cfg.post_leg1_min_roundtrip_net_bps = Some(-2.0);
    cfg.validate().unwrap();

    // Leg-1 sold TradeXYZ @ 100.10 (first_leg=Hedge, first_buy=false -> second_leg=Primary, buy).
    // Legacy +1.0 bp floor caps buy at ~100.02697; -2.0 bp post-Leg-1 floor allows up to ~100.05697.
    let legacy_bound = cfg
        .entry_leg2_adverse_bound(LegRole::Hedge, false, Decimal::ONE, dec("100.10"))
        .unwrap();
    let rescue_bound = cfg
        .post_leg1_adverse_bound(LegRole::Hedge, false, Decimal::ONE, dec("100.10"))
        .unwrap();
    assert!(legacy_bound < dec("100.03") && legacy_bound > dec("100.02"));
    assert!(rescue_bound < dec("100.06") && rescue_bound > dec("100.05"));

    // Deep negative floor (-10.0 bp) must NOT be silently clamped to gross >= 0 (net -6.3 bp)!
    cfg.post_leg1_min_roundtrip_net_bps = Some(-10.0);
    let deep_bound = cfg
        .post_leg1_adverse_bound(LegRole::Hedge, false, Decimal::ONE, dec("100.10"))
        .unwrap();
    assert!(
        deep_bound > dec("100.13"),
        "post-Leg-1 -10 bp floor must allow buying above Leg-1 sell price to avoid -25 bp unwind, got {deep_bound}"
    );

    // End-to-end `resolve_entry_leg2_fast_repricing` with -2.0 bp floor:
    cfg.post_leg1_min_roundtrip_net_bps = Some(-2.0);
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    p_sim.set_tick_size(dec("0.01"));
    h_sim.set_tick_size(dec("0.01"));
    p_sim.set_fast_book_max_age_ms(Some(5_000));
    h_sim.set_fast_book_max_age_ms(Some(5_000));
    let decision_p = l2(10_000, "99.99", "100.00");
    let decision_h = l2(10_000, "100.10", "100.11");
    p_sim.set_book(decision_p.clone());
    h_sim.set_book(decision_h);
    let mut coord =
        PairBasisCoordinator::new(cfg, p_sim.clone(), h_sim, 1_000.0, 20_000, None).unwrap();

    // Case 1: Leg-2 ask ticks adversely from 100.00 -> 100.04 (beyond +1 bp legacy bound, INSIDE -2 bp floor).
    // `second_px` (decision static 8bp limit) = 100.08. Fresh ask=100.04 => fresh_slip=100.120032 (> 100.08, adverse).
    // Must clamp cleanly to rescue_bound (~100.05697 -> wire 100.05 >= ask 100.04)!
    p_sim.set_book(l2(10_050, "100.03", "100.04"));
    let mut scale = Decimal::ONE;
    let fx = Some(FxQuote::new(1.0, 1.0, 10_050));
    let rep1 = coord
        .resolve_entry_leg2_fast_repricing(
            LegRole::Hedge,
            false,
            LegRole::Primary,
            true,
            dec("0.25"),
            dec("100.08"),
            &decision_p,
            Some(dec("100.10")),
            &mut scale,
            fx,
            10_050,
            None,
        )
        .expect("adverse move inside -2.0 bp floor must reprice cleanly");
    let px1 = rep1.repriced_px.unwrap();
    assert!(px1 >= dec("100.04") && px1 <= rescue_bound);

    // Case 2: Leg-2 ask jumps to 100.07 (BEYOND -2.0 bp floor ~100.0569, while stale second_px=100.08!).
    // With tick_size = 0.01, must quantize adverse_cap conservatively to 100.05 (never raw unquantized
    // decimal, never wider stale 100.08!).
    p_sim.set_book(l2(10_100, "100.06", "100.07"));
    let fx2 = Some(FxQuote::new(1.0, 1.0, 10_100));
    let rep2 = coord
        .resolve_entry_leg2_fast_repricing(
            LegRole::Hedge,
            false,
            LegRole::Primary,
            true,
            dec("0.25"),
            dec("100.08"),
            &decision_p,
            Some(dec("100.10")),
            &mut scale,
            fx2,
            10_100,
            None,
        )
        .expect(
            "must clamp to quantized adverse_cap rather than falling back to wider stale second_px",
        );
    assert_eq!(rep2.repriced_px.unwrap(), dec("100.05"));

    // Case 3 (Carbon P1-1): Coarse tick_size = 0.10 where live_touch = 100.05 lies strictly inside
    // (floor_tick(adverse_cap) = 100.00, raw_adverse_cap = 100.0569]. Must clamp cleanly to 100.00
    // (NEVER return None and fall back to wider stale second_px = 100.08!).
    p_sim.set_tick_size(dec("0.10"));
    p_sim.set_book(l2(10_150, "100.04", "100.05"));
    let fx3 = Some(FxQuote::new(1.0, 1.0, 10_150));
    let rep3 = coord
        .resolve_entry_leg2_fast_repricing(
            LegRole::Hedge,
            false,
            LegRole::Primary,
            true,
            dec("0.25"),
            dec("100.08"),
            &decision_p,
            Some(dec("100.10")),
            &mut scale,
            fx3,
            10_150,
            None,
        )
        .expect("coarse tick inside (floor(cap), raw_cap] must clamp to floor tick, not stale second_px");
    assert_eq!(rep3.repriced_px.unwrap(), dec("100.00"));
}

#[test]
fn m50_passive_exit_min_notional_mult_gates_small_clips_to_ioc() {
    let mut cfg = arcus_xyz_cfg();
    for bad in [0.5, 20.1, f64::NAN] {
        cfg.passive_exit_min_notional_mult = Some(bad);
        assert!(cfg.validate().is_err());
    }
    cfg.passive_exit_wait_ms = 3_500;
    cfg.passive_exit_min_notional_mult = Some(3.0);
    cfg.passive_exit_rth_fee_scaled_ioc = Some(PassiveExitFeeScaledIocConfig {
        min_edge_bp: 1.0,
        fee_gap_mult: 1.67,
        max_observed_arrival_ms: Some(450),
    });
    cfg.validate().unwrap();

    let pb = l2(10_000, "100.00", "100.01");
    let hb = l2(10_000, "100.03", "100.04");
    let mk_eval = |qty: &str| PassiveExitEval {
        first_leg: LegRole::Hedge,
        first_buy: false,
        reduce_only: true,
        timed_out: false,
        qty: dec(qty),
        primary_book: &pb,
        hedge_book: &hb,
        primary_limit_px: dec("100.10"),
        hedge_limit_px: dec("99.95"),
        primary_price_scale: Decimal::ONE,
    };
    // $25 position < 3.0 * $10 = $30 -> bypassed directly to IOC, NOT latency-gated!
    assert!(!should_use_passive_leg1_exit_at_latency(
        &cfg,
        mk_eval("0.25"),
        SessionRegime::OffHours,
        None
    ));
    assert!(!should_use_passive_leg1_exit_at_latency(
        &cfg,
        mk_eval("0.25"),
        SessionRegime::UsRth,
        None
    ));
    assert!(!is_passive_exit_arrival_latency_gated(
        &cfg,
        mk_eval("0.25"),
        SessionRegime::UsRth,
        None
    ));
    // $35 position >= $30 -> passive exit remains active when arrival latency is unmeasured!
    assert!(should_use_passive_leg1_exit_at_latency(
        &cfg,
        mk_eval("0.35"),
        SessionRegime::UsRth,
        None
    ));
}

#[test]
fn m50_validate_checks_session_bands_and_kalman_effective_max_hold_and_slippage_quantization() {
    let mut cfg = arcus_xyz_cfg();
    cfg.max_hold_ms = 43_200_000;
    cfg.exit_taper_start_ms = Some(21_600_000);
    cfg.exit_taper_floor_bp = Some(-0.5);
    cfg.session_bands = Some(BasisSessionBandsConfig {
        enabled: true,
        us_rth: BasisSessionBandParams {
            entry_bp: 2.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            slippage_bps: 8.0,
            persist_ms: None,
        },
        non_rth: BasisSessionBandParams {
            entry_bp: 3.0,
            exit_bp: -1.0,
            max_entry_bp: 80.0,
            slippage_bps: 8.0,
            persist_ms: None,
        },
    });
    // floor_bp (-0.5) > min_reachable_exit_bp (-1.0) MUST fail validate()!
    assert!(cfg.validate().is_err());

    cfg.exit_taper_floor_bp = Some(-1.5);
    cfg.timeout_exit_min_edge_bp = Some(-0.5);
    // timeout_exit_min_edge_bp (-0.5) > min_reachable_exit_bp (-1.0) MUST fail validate()!
    assert!(cfg.validate().is_err());

    cfg.timeout_exit_min_edge_bp = Some(-2.0);
    cfg.validate().unwrap();

    // kalman_basis.max_hold_ms_cap <= exit_taper_start_ms MUST fail validate()!
    cfg.kalman_basis = Some(KalmanBasisConfig {
        max_hold_ms_cap: 10_000_000,
        ..Default::default()
    });
    assert!(cfg.validate().is_err());
}

#[test]
fn m50_kalman_preview_unchanged_bbo_matches_basis_core_and_canary_toml_validates() {
    let mut cfg = test_cfg(
        "m50_kalman",
        test_spec(VenueKind::TradeXyz, "xyz:NVDA"),
        test_spec(VenueKind::Entropy, "io:NVDA"),
    );
    cfg.kalman_basis = Some(KalmanBasisConfig {
        ou_min_samples: 4,
        min_dislocation_bps: 3.0,
        max_dislocation_bps: 50.0,
        max_gap_ms: 5_000,
        ..Default::default()
    });
    let mut eng = BasisCoreEngine::new(
        cfg.to_basis_core_config(),
        cfg.to_leg_constraints().unwrap(),
    )
    .unwrap();
    let dl = DailyLossGuard::open(None, 0.05, 1_000.0, 20_000).unwrap();
    let mut x_bp = 0.0_f64;
    let shocks = [
        2.0, 1.5, -1.0, -2.0, -1.5, 1.0, 2.0, 0.5, -1.5, -1.0, 1.5, -15.0,
    ];
    let mut last_pb = l2(100_000, "99.998", "100.002");
    let mut last_hb = l2(100_000, "99.998", "100.002");
    for (i, &sh) in shocks.iter().enumerate() {
        x_bp = 0.65 * x_bp + sh;
        let ts = 100_000 + (i as u64) * 1_000;
        let p_mid = 100.0 * (1.0 + x_bp / 10_000.0);
        last_pb = l2(
            ts,
            &format!("{:.4}", p_mid - 0.002),
            &format!("{:.4}", p_mid + 0.002),
        );
        last_hb = l2(ts, "99.998", "100.002");
        let _ = eng.on_books_with_context(
            BasisCoreBooksInput {
                now_ms: ts,
                primary: &last_pb,
                hedge: &last_hb,
                daily_loss: &dl,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            },
            BasisMarketContext::default(),
        );
    }
    // Same unchanged BBO re-evaluated 10s later (> max_gap_ms=5s): BasisCore reuses last_kalman_snapshot,
    // so preview_kalman_entry_allowed_for_books MUST also return true (unlike raw preview_kalman_entry_allowed)!
    assert!(preview_kalman_entry_allowed_for_books(
        &eng,
        125_000,
        &last_pb,
        &last_hb,
        -15.0,
        1.0,
        SessionRegime::UsRth,
        true
    ));
    // Same source_ms with conflicting price MUST return false!
    let conflict_pb = l2(last_pb.source_ms, "99.50", "99.51");
    assert!(!preview_kalman_entry_allowed_for_books(
        &eng,
        125_000,
        &conflict_pb,
        &last_hb,
        -15.0,
        1.0,
        SessionRegime::UsRth,
        true
    ));

    // Verify M50 canary TOML expands cleanly with hardened caps and parameters.
    let toml_text = include_str!("../../config.pair_basis.canary_zero_lighter.example.toml");
    let portfolio: PairPortfolioConfig = toml::from_str(toml_text).unwrap();
    assert_eq!(
        portfolio.flat_ranking_mode,
        PortfolioFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 1.0,
        }
    );
    let expanded = portfolio.expand_and_validate().unwrap();
    assert_eq!(expanded.len(), 34);
    for (slot, _) in &expanded {
        assert_eq!(slot.clip_usd, 25.0);
        assert_eq!(slot.max_notional_usd, 32.0);
        assert_eq!(slot.max_order_usd, 40.0);
        assert_eq!(slot.max_total_notional_usd, 32.0);
        assert_eq!(slot.base_imr_fraction, Some(0.52));
        assert_eq!(slot.post_leg1_min_roundtrip_net_bps, Some(-2.0));
        assert_eq!(slot.passive_exit_min_notional_mult, Some(3.0));
        assert_eq!(
            slot.passive_exit_rth_fee_scaled_ioc
                .and_then(|c| c.max_observed_arrival_ms),
            Some(450)
        );
    }

    // Carbon P0-2 runtime verification on an expanded canary slot (`arcus_xyz_wdc`):
    // 1) Entry sizes to full ~$25 single-leg clip (NOT halved to $12.50),
    // 2) Same-pair 2nd entry is impossible ($32 - $25 = $7 < $10 min notional),
    // 3) +10% mark rally ($100 -> $110, $27.40 > $25) exits cleanly in a single slice!
    let mut wdc_slot = expanded
        .into_iter()
        .find(|(s, _)| s.pair_id == "arcus_xyz_wdc")
        .unwrap()
        .0;
    wdc_slot.persist_ms = 0;
    wdc_slot.post_trade_refresh_lock = false;
    let mut wdc_eng = BasisCoreEngine::new(
        wdc_slot.to_basis_core_config(),
        wdc_slot.to_leg_constraints().unwrap(),
    )
    .unwrap();
    let dl_wdc = DailyLossGuard::open(None, 0.05, 500.0, 20_000).unwrap();
    let p_ent = l2(200_000, "99.99", "100.00");
    let h_ent = l2(200_000, "100.20", "100.21");
    let act_ent = wdc_eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: 200_000,
            primary: &p_ent,
            hedge: &h_ent,
            daily_loss: &dl_wdc,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext::default(),
    );
    let entered_qty = match act_ent {
        crate::strategy::basis_core::BasisCoreAction::EnterPairIoc {
            direction_primary_buy: true,
            qty,
            ..
        } => {
            assert!(
                qty >= dec("0.24") && qty <= dec("0.25"),
                "canary entry must size to ~$25 clip, got qty={qty}"
            );
            qty
        }
        other => panic!("expected canary entry, got {other:?}"),
    };
    wdc_eng.reconcile_positions(entered_qty, -entered_qty, 200_000, 200_000, 200_000);
    // Same-pair 2nd entry MUST NOT double when basis stays wide ($32 - $25 = $7 < $10 min notional).
    let act_dup = wdc_eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: 201_000,
            primary: &l2(201_000, "99.99", "100.00"),
            hedge: &l2(201_000, "100.20", "100.21"),
            daily_loss: &dl_wdc,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext::default(),
    );
    assert!(
        !matches!(
            act_dup,
            crate::strategy::basis_core::BasisCoreAction::EnterPairIoc { .. }
        ),
        "max_notional_usd=32 must prevent 2nd $25 clip on the same pair, got {act_dup:?}"
    );
    // +10% rally ($100 -> $110, notional ~$27.40 > $25) must exit the entire position in 1 slice!
    let act_exit = wdc_eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: 202_000,
            primary: &l2(202_000, "110.05", "110.06"),
            hedge: &l2(202_000, "110.00", "110.01"),
            daily_loss: &dl_wdc,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext::default(),
    );
    match act_exit {
        crate::strategy::basis_core::BasisCoreAction::ExitPairIoc { qty, .. } => {
            assert_eq!(
                qty, entered_qty,
                "max_order_usd=40 must close entire +10% rallied position in a single slice"
            );
        }
        other => panic!("expected full single-slice exit after +10% rally, got {other:?}"),
    }
}
