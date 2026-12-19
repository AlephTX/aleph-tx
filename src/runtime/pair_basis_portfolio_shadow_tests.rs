use super::*;
use crate::runtime::pair_basis_portfolio::{build_hybrid_book_ports, build_shm_ports};
use crate::runtime::venue_port::adapters::{
    HybridBookPort, PublicRestBookPort, SimOrderOutcome, SimVenuePort,
};
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;
use aleph_domain::MonotonicNs;
use aleph_shm::{DEPTH_MAGIC_V12, NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
struct FixedClock(Arc<AtomicU64>);
impl FixedClock {
    fn new(ms: u64) -> Self {
        Self(Arc::new(AtomicU64::new(ms)))
    }
    fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}
impl Clock for FixedClock {
    fn now_monotonic_ns(&self) -> MonotonicNs {
        MonotonicNs(self.0.load(Ordering::SeqCst).saturating_mul(1_000_000))
    }

    fn now_unix_ns(&self) -> u64 {
        self.0.load(Ordering::SeqCst).saturating_mul(1_000_000)
    }

    fn now_unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn mk_spec(venue: VenueKind, market: &str, settlement: Option<&str>) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: settlement.map(str::to_owned),
        maker_fee_bps: 0.0,
        taker_fee_bps: 1.0,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 2),
        min_order_size: Decimal::new(1, 2),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_pair_cfg(
    pair_id: &str,
    primary: VenueMarketSpec,
    hedge: VenueMarketSpec,
    dry_run: bool,
) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: pair_id.to_owned(),
        primary,
        hedge,
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 50.0,
        max_total_notional_usd: 40.0,
        max_hold_ms: 3_600_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: None,
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: None,
        passive_exit_wait_ms: 0,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    }
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        ts,
        ts,
        Decimal::from_str(bid).unwrap(),
        Decimal::from(100),
        Decimal::from_str(ask).unwrap(),
        Decimal::from(100),
    )
    .unwrap()
}

fn seed_healthy_quorum(ts: u64, usdg_px: f64, usdc_px: f64, id: u64) -> pegs::PegSnapshot {
    let mut snap = pegs::PegSnapshot::default();
    snap.record_test_trade(0, ts, usdg_px, id, ts);
    snap.record_test_trade(1, ts, usdg_px, id, ts);
    snap.record_test_trade(2, ts, usdc_px, id, ts);
    snap.record_test_trade(3, ts, usdc_px, id, ts);
    snap
}

#[tokio::test]
async fn shadow_and_live_fx_parity_across_fresh_loss_stale_depeg_and_recovery() {
    let t0 = 1_700_000_000_000_u64;
    let clock = FixedClock::new(t0);
    let mk_coord = |dry_run: bool| {
        let p_spec = mk_spec(VenueKind::Arcus, "NVDA-USD", Some("USDG"));
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", Some("USDC"));
        let cfg = mk_pair_cfg("arcus_xyz_nvda", p_spec.clone(), h_spec.clone(), dry_run);
        let p = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h = SimVenuePort::new(h_spec, 500.0).unwrap();
        let c =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1_000.0, 20_000, None).unwrap();
        (c, p, h)
    };
    let (mut single_shadow, sp, sh) = mk_coord(true);
    let (mut port_shadow, pp, ph) = mk_coord(true);
    let (mut live_ref, lp, lh) = mk_coord(false);
    let mut s_reasons = BTreeMap::new();
    let mut p_reasons = BTreeMap::new();
    let mut s_last = None;
    let mut p_last = None;

    let (tx, rx) = watch::channel(pegs::PegSnapshot::default());
    let max_age = live_ref.config().cross_stablecoin_max_fx_age_ms;

    // 1. Degraded offline seed (empty PegSnapshot): all 3 block with missing_cross_stablecoin_fx_quote.
    for (p, h) in [(&sp, &sh), (&pp, &ph), (&lp, &lh)] {
        p.set_book(mk_book(t0, "99.98", "100.00"));
        h.set_book(mk_book(t0, "100.20", "100.22"));
    }
    clock.set(t0);
    let out_s = step_shadow_coordinator(
        &mut single_shadow,
        &clock,
        Some(&rx),
        false,
        &mut s_reasons,
        &mut s_last,
    )
    .await
    .unwrap();
    let out_p = step_shadow_coordinator(
        &mut port_shadow,
        &clock,
        Some(&rx),
        false,
        &mut p_reasons,
        &mut p_last,
    )
    .await
    .unwrap();
    let out_l = live_ref
        .step_live(
            &clock,
            |p_ccy, h_ccy, now_ms| {
                pegs::current_fx_quote(&rx, p_ccy, h_ccy, now_ms, max_age, PEG_MAX_FUTURE_SKEW_MS)
            },
            |_| None,
        )
        .await
        .unwrap();
    for out in [&out_s, &out_p, &out_l] {
        assert!(
            matches!(out, PairStepOutcome::Hold { reason } if reason == "missing_cross_stablecoin_fx_quote"),
            "{out:?}"
        );
    }
    assert_eq!(single_shadow.metrics().signals_enter, 0);
    assert_eq!(port_shadow.metrics().signals_enter, 0);
    assert_eq!(live_ref.metrics().signals_enter, 0);
    // Invalid FX tick must NOT record valid observations or pollute best_long_primary_edge_bp with unscaled 20bp.
    assert_eq!(single_shadow.metrics().valid_observations, 0);
    assert_eq!(port_shadow.metrics().valid_observations, 0);
    assert_eq!(live_ref.metrics().valid_observations, 0);
    assert_eq!(single_shadow.metrics().best_long_primary_edge_bp, 0.0);
    assert_eq!(port_shadow.metrics().best_long_primary_edge_bp, 0.0);
    assert_eq!(live_ref.metrics().best_long_primary_edge_bp, 0.0);
    assert_eq!(s_last.as_deref(), Some("missing_cross_stablecoin_fx_quote"));
    assert_eq!(p_last.as_deref(), Some("missing_cross_stablecoin_fx_quote"));

    // 2. Fresh 2-source quorum with non-1:1 FX (USDG=0.9985, USDC=1.0000 -> -15 bp FX shift):
    //    Raw books p_ask=100.00, h_bid=100.00 look 0 bp at 1:1 parity, but scaled primary ask is
    //    99.85 -> +15.02 bp > 9.0 bp hurdle => all 3 paths compute identical scaled edge & enter!
    let t1 = t0 + 1_000;
    tx.send_replace(seed_healthy_quorum(t1, 0.9985, 1.0, 2));
    for (p, h) in [(&sp, &sh), (&pp, &ph), (&lp, &lh)] {
        p.set_book(mk_book(t1, "99.99", "100.00"));
        h.set_book(mk_book(t1, "100.00", "100.01"));
    }
    lp.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    lh.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    clock.set(t1);
    let out_s = step_shadow_coordinator(
        &mut single_shadow,
        &clock,
        Some(&rx),
        false,
        &mut s_reasons,
        &mut s_last,
    )
    .await
    .unwrap();
    let out_p = step_shadow_coordinator(
        &mut port_shadow,
        &clock,
        Some(&rx),
        false,
        &mut p_reasons,
        &mut p_last,
    )
    .await
    .unwrap();
    let out_l = live_ref
        .step_live(
            &clock,
            |p_ccy, h_ccy, now_ms| {
                pegs::current_fx_quote(&rx, p_ccy, h_ccy, now_ms, max_age, PEG_MAX_FUTURE_SKEW_MS)
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out_s,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(matches!(
        out_p,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(matches!(
        out_l,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let expected_scaled_edge_bp = ((100.0 - 99.85) / 99.85) * 10_000.0; // ~15.0225 bp
    assert_eq!(single_shadow.metrics().valid_observations, 1);
    assert_eq!(port_shadow.metrics().valid_observations, 1);
    assert_eq!(live_ref.metrics().valid_observations, 1);
    assert!(
        (single_shadow.metrics().best_long_primary_edge_bp - expected_scaled_edge_bp).abs() < 1e-4,
        "single={}",
        single_shadow.metrics().best_long_primary_edge_bp
    );
    assert!(
        (port_shadow.metrics().best_long_primary_edge_bp - expected_scaled_edge_bp).abs() < 1e-4,
        "port={}",
        port_shadow.metrics().best_long_primary_edge_bp
    );
    assert!(
        (live_ref.metrics().best_long_primary_edge_bp - expected_scaled_edge_bp).abs() < 1e-4,
        "live={}",
        live_ref.metrics().best_long_primary_edge_bp
    );
    assert!(s_last.is_none() && p_last.is_none());

    // Reset live_ref flat for the subsequent entry-blocking comparisons.
    let (mut live_ref, lp, lh) = mk_coord(false);
    let set_books = |ts: u64, p_bid: &str, p_ask: &str, h_bid: &str, h_ask: &str| {
        for (p, h) in [(&sp, &sh), (&pp, &ph), (&lp, &lh)] {
            p.set_book(mk_book(ts, p_bid, p_ask));
            h.set_book(mk_book(ts, h_bid, h_ask));
        }
    };

    // 3. Quorum loss (1 USDG source fails -> Unavailable).
    let t2 = t1 + 1_000;
    tx.send_modify(|s| s.record_test_unavailable(0, t2));
    set_books(t2, "99.98", "100.00", "100.20", "100.22");
    clock.set(t2);
    for out in [
        step_shadow_coordinator(
            &mut single_shadow,
            &clock,
            Some(&rx),
            false,
            &mut s_reasons,
            &mut s_last,
        )
        .await
        .unwrap(),
        step_shadow_coordinator(
            &mut port_shadow,
            &clock,
            Some(&rx),
            false,
            &mut p_reasons,
            &mut p_last,
        )
        .await
        .unwrap(),
        live_ref
            .step_live(
                &clock,
                |p_ccy, h_ccy, now_ms| {
                    pegs::current_fx_quote(
                        &rx,
                        p_ccy,
                        h_ccy,
                        now_ms,
                        max_age,
                        PEG_MAX_FUTURE_SKEW_MS,
                    )
                },
                |_| None,
            )
            .await
            .unwrap(),
    ] {
        assert!(
            matches!(&out, PairStepOutcome::Hold { reason } if reason == "missing_cross_stablecoin_fx_quote"),
            "{out:?}"
        );
    }

    // 4. Stale FX (> 60s old): all 3 block identically.
    let t3 = t2 + 70_000;
    set_books(t3, "99.98", "100.00", "100.20", "100.22");
    clock.set(t3);
    for out in [
        step_shadow_coordinator(
            &mut single_shadow,
            &clock,
            Some(&rx),
            false,
            &mut s_reasons,
            &mut s_last,
        )
        .await
        .unwrap(),
        step_shadow_coordinator(
            &mut port_shadow,
            &clock,
            Some(&rx),
            false,
            &mut p_reasons,
            &mut p_last,
        )
        .await
        .unwrap(),
        live_ref
            .step_live(
                &clock,
                |p_ccy, h_ccy, now_ms| {
                    pegs::current_fx_quote(
                        &rx,
                        p_ccy,
                        h_ccy,
                        now_ms,
                        max_age,
                        PEG_MAX_FUTURE_SKEW_MS,
                    )
                },
                |_| None,
            )
            .await
            .unwrap(),
    ] {
        assert!(
            matches!(&out, PairStepOutcome::Hold { reason } if reason == "missing_cross_stablecoin_fx_quote"),
            "{out:?}"
        );
    }

    // 5. Depeg excursion (USDG=0.995 -> 50.00 bp > 30 bp cap).
    let t4 = t3 + 1_000;
    tx.send_replace(seed_healthy_quorum(t4, 0.995, 1.0, 3));
    set_books(t4, "99.98", "100.00", "100.20", "100.22");
    clock.set(t4);
    for out in [
        step_shadow_coordinator(
            &mut single_shadow,
            &clock,
            Some(&rx),
            false,
            &mut s_reasons,
            &mut s_last,
        )
        .await
        .unwrap(),
        step_shadow_coordinator(
            &mut port_shadow,
            &clock,
            Some(&rx),
            false,
            &mut p_reasons,
            &mut p_last,
        )
        .await
        .unwrap(),
        live_ref
            .step_live(
                &clock,
                |p_ccy, h_ccy, now_ms| {
                    pegs::current_fx_quote(
                        &rx,
                        p_ccy,
                        h_ccy,
                        now_ms,
                        max_age,
                        PEG_MAX_FUTURE_SKEW_MS,
                    )
                },
                |_| None,
            )
            .await
            .unwrap(),
    ] {
        assert!(
            matches!(&out, PairStepOutcome::Hold { reason } if reason == "cross_stablecoin_depeg:50.00bp"),
            "{out:?}"
        );
    }
    assert_eq!(s_reasons.get("cross_stablecoin_depeg:50.00bp"), Some(&1));
    assert_eq!(p_reasons, s_reasons);

    // 6. Recovery (fresh USDG=0.9998 quorum): all 3 resume entries identically.
    let t5 = t4 + 1_000;
    tx.send_replace(seed_healthy_quorum(t5, 0.9998, 1.0, 4));
    set_books(t5, "99.98", "100.00", "100.20", "100.22");
    lp.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    lh.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    clock.set(t5);
    let out_s = step_shadow_coordinator(
        &mut single_shadow,
        &clock,
        Some(&rx),
        false,
        &mut s_reasons,
        &mut s_last,
    )
    .await
    .unwrap();
    let out_p = step_shadow_coordinator(
        &mut port_shadow,
        &clock,
        Some(&rx),
        false,
        &mut p_reasons,
        &mut p_last,
    )
    .await
    .unwrap();
    let out_l = live_ref
        .step_live(
            &clock,
            |p_ccy, h_ccy, now_ms| {
                pegs::current_fx_quote(&rx, p_ccy, h_ccy, now_ms, max_age, PEG_MAX_FUTURE_SKEW_MS)
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out_s,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(matches!(
        out_p,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(matches!(
        out_l,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(single_shadow.metrics().signals_enter, 2);
    assert_eq!(port_shadow.metrics().signals_enter, 2);
    assert_eq!(single_shadow.metrics().fx_blocks, 4);
    assert_eq!(port_shadow.metrics().fx_blocks, 4);
}

#[tokio::test]
async fn shadow_same_stablecoin_skips_peg_feed_and_assume_parity_excludes_readiness() {
    let (rx_same, src_same) = init_shadow_fx_feed(false, false).await;
    assert!(rx_same.is_none());
    assert_eq!(src_same, "not_required");

    let (rx_parity, src_parity) = init_shadow_fx_feed(true, true).await;
    assert!(rx_parity.is_none());
    assert_eq!(src_parity, "assumed_parity_1_to_1");

    let t0 = 1_700_000_000_000_u64;
    let clock = FixedClock::new(t0);
    let p_spec = mk_spec(VenueKind::Arcus, "NVDA-USD", Some("USDG"));
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", Some("USDC"));
    let cfg = mk_pair_cfg("parity_diag", p_spec.clone(), h_spec.clone(), true);
    let p = SimVenuePort::new(p_spec, 500.0).unwrap();
    let h = SimVenuePort::new(h_spec, 500.0).unwrap();
    p.set_book(mk_book(t0, "99.98", "100.00"));
    h.set_book(mk_book(t0, "100.20", "100.22"));
    let mut coord = PairBasisCoordinator::new(cfg, p, h, 1_000.0, 20_000, None).unwrap();
    let mut reasons = BTreeMap::new();
    let mut last = None;
    let out = step_shadow_coordinator(&mut coord, &clock, None, true, &mut reasons, &mut last)
        .await
        .unwrap();
    assert!(matches!(
        out,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(reasons.is_empty() && last.is_none());

    // Zero-observation shadow run cannot claim readiness even without --assume-fx-parity.
    let same_cfg = mk_pair_cfg(
        "same_ccy",
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA", Some("USDC")),
        mk_spec(VenueKind::Entropy, "io:NVDA", Some("USDC")),
        true,
    );
    let r_zero = run_single_shadow_with_options(
        same_cfg.clone(),
        ShadowOptions {
            duration_secs: 0,
            poll_ms: 50,
            assume_fx_parity: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(r_zero.fx_source, "not_required");
    assert_eq!(r_zero.valid_observations, 0);
    assert!(!r_zero.assume_fx_parity);
    assert!(!r_zero.readiness_eligible);

    let r_diag = run_single_shadow_with_options(
        same_cfg,
        ShadowOptions {
            duration_secs: 0,
            poll_ms: 50,
            assume_fx_parity: true,
        },
    )
    .await
    .unwrap();
    assert!(r_diag.assume_fx_parity);
    assert!(!r_diag.readiness_eligible);

    // Portfolio report ranks slots with valid observations ahead of unobserved slots and
    // requires valid_observations > 0 on every slot + !assume_fx_parity for readiness_eligible.
    let unobserved_slot = PortfolioShadowSlotReport {
        pair_id: "unobserved_high_raw".into(),
        primary: "arcus:NVDA-USD".into(),
        hedge: "tradexyz:xyz:NVDA".into(),
        rt_taker_fee_bps: 3.15,
        best_edge_bp: 0.0,
        fx_block_reasons: BTreeMap::from([("missing_cross_stablecoin_fx_quote".into(), 1)]),
        last_fx_block_reason: Some("missing_cross_stablecoin_fx_quote".into()),
        metrics: PairBasisMetrics {
            ticks: 1,
            valid_observations: 0,
            fx_blocks: 1,
            ..Default::default()
        },
        primary_shm_hits: 0,
        primary_rest_fallbacks: 0,
        hedge_shm_hits: 0,
        hedge_rest_fallbacks: 0,
    };
    let observed_slot = PortfolioShadowSlotReport {
        pair_id: "observed_valid".into(),
        primary: "tradexyz:xyz:NVDA".into(),
        hedge: "entropy:io:NVDA".into(),
        rt_taker_fee_bps: 1.80,
        best_edge_bp: -2.0,
        fx_block_reasons: BTreeMap::new(),
        last_fx_block_reason: None,
        metrics: PairBasisMetrics {
            ticks: 1,
            valid_observations: 1,
            ..Default::default()
        },
        primary_shm_hits: 1,
        primary_rest_fallbacks: 0,
        hedge_shm_hits: 1,
        hedge_rest_fallbacks: 0,
    };
    let partial = build_portfolio_shadow_report(
        "p1",
        5,
        "public_peg_quorum",
        false,
        vec![unobserved_slot, observed_slot.clone()],
    );
    assert_eq!(partial.pairs[0].pair_id, "observed_valid");
    assert_eq!(partial.total_valid_observations, 1);
    assert!(!partial.readiness_eligible);

    let ready = build_portfolio_shadow_report(
        "p2",
        5,
        "public_peg_quorum",
        false,
        vec![observed_slot.clone()],
    );
    assert!(ready.readiness_eligible);
    let parity =
        build_portfolio_shadow_report("p3", 5, "assumed_parity_1_to_1", true, vec![observed_slot]);
    assert!(!parity.readiness_eligible);
}

#[tokio::test]
async fn shared_shm_initializer_preserves_overrides_missing_paths_and_single_leg_fallback() {
    let mut cfg = mk_pair_cfg(
        "shm_test",
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA", Some("USDC")),
        mk_spec(VenueKind::Entropy, "io:NVDA", Some("USDC")),
        true,
    );
    let (p0, h0) = build_shm_ports(&cfg);
    assert!(p0.is_none() && h0.is_none());

    let uid = uuid::Uuid::new_v4();
    let dir = std::env::temp_dir().join(format!("aleph_shadow_shm_{uid}"));
    std::fs::create_dir_all(&dir).unwrap();
    struct RemoveDirGuard(std::path::PathBuf);
    impl Drop for RemoveDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _dir_guard = RemoveDirGuard(dir.clone());
    let bbo_path = dir.join("bbo.shm");
    let depth_path = dir.join("depth.shm");
    let version_hdr = NUM_SYMBOLS * 8;
    let mut bbo_buf = vec![0_u8; version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64];
    bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
    let now_ms = 1_700_000_000_000_u64;
    let p_ex: u8 = 7;
    assert_ne!(p_ex, cfg.primary.venue.default_shm_exchange_id());
    assert_ne!(p_ex, cfg.hedge.venue.default_shm_exchange_id());
    let off = version_hdr + usize::from(p_ex) * 64;
    bbo_buf[off..off + 4].copy_from_slice(&2_u32.to_le_bytes());
    bbo_buf[off + 4] = 1;
    bbo_buf[off + 5] = p_ex;
    bbo_buf[off + 8..off + 16].copy_from_slice(&(now_ms * 1_000_000).to_le_bytes());
    bbo_buf[off + 16..off + 24].copy_from_slice(&100.0_f64.to_le_bytes());
    bbo_buf[off + 24..off + 32].copy_from_slice(&5.0_f64.to_le_bytes());
    bbo_buf[off + 32..off + 40].copy_from_slice(&100.1_f64.to_le_bytes());
    bbo_buf[off + 40..off + 48].copy_from_slice(&4.0_f64.to_le_bytes());
    bbo_buf[off + 48..off + 56].copy_from_slice(&(now_ms * 1_000_000).to_ne_bytes());
    std::fs::write(&bbo_path, &bbo_buf).unwrap();

    let mut depth_buf = vec![0_u8; version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256];
    depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);
    std::fs::write(&depth_path, &depth_buf).unwrap();

    cfg.shm_bbo_path = Some(bbo_path.display().to_string());
    cfg.shm_depth_path = Some(depth_path.display().to_string());
    cfg.primary.shm_symbol_id = Some(0);
    cfg.primary.shm_exchange_id = Some(p_ex);
    cfg.hedge.shm_exchange_id = None;

    let (p_shm, h_shm) = build_shm_ports(&cfg);
    let p_shm = p_shm.expect("primary SHM port");
    let h_shm = h_shm.expect("hedge SHM port");
    assert_eq!(p_shm.exchange_id(), p_ex);
    assert_eq!(
        h_shm.exchange_id(),
        cfg.hedge.venue.default_shm_exchange_id()
    );
    assert!(
        p_shm.try_read_sync().is_ok(),
        "populated primary slot reads"
    );
    assert!(
        h_shm.try_read_sync().is_err(),
        "unpopulated hedge slot falls back"
    );

    let (p_hyb, h_hyb) = build_hybrid_book_ports(&cfg).unwrap();
    assert_eq!(p_hyb.shm_exchange_id(), Some(p_ex));
    assert_eq!(
        h_hyb.shm_exchange_id(),
        Some(cfg.hedge.venue.default_shm_exchange_id())
    );
    let book = p_hyb.fetch_book(now_ms).await.expect("primary SHM hit");
    assert_eq!(book.bid_px, Decimal::from(100));
    assert_eq!(p_hyb.shm_hits(), 1);
    assert_eq!(p_hyb.rest_fallbacks(), 0);

    // Exercise actual loopback REST fallback on an unpopulated hedge SHM slot and verify counters.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let rest_hits = Arc::new(AtomicU64::new(0));
    let rest_hits_srv = rest_hits.clone();
    let srv = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            rest_hits_srv.fetch_add(1, Ordering::SeqCst);
            let body = format!(
                r#"{{"symbol":"NVDA-USD","updateType":"snapshot","timestamp":{now_ms},"levels":[[{{"px":"100.2","sz":"6.0"}}],[{{"px":"100.4","sz":"5.0"}}]]}}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let bulk_spec = mk_spec(VenueKind::Bulk, "NVDA-USD", Some("USDC"));
    let mut bulk_cfg = cfg.clone();
    bulk_cfg.hedge = bulk_spec.clone();
    let (_, bulk_h_shm) = build_shm_ports(&bulk_cfg);
    let bulk_rest =
        PublicRestBookPort::new_bulk_with_base(bulk_spec.clone(), format!("http://{addr}"))
            .unwrap();
    let bulk_h_hyb =
        HybridBookPort::with_rest(bulk_spec, bulk_h_shm, bulk_rest, cfg.max_book_age_ms);
    let fb_book = bulk_h_hyb
        .fetch_book(now_ms)
        .await
        .expect("hedge loopback REST fallback");
    assert_eq!(fb_book.bid_px, Decimal::from_str("100.2").unwrap());
    assert_eq!(bulk_h_hyb.shm_hits(), 0);
    assert_eq!(bulk_h_hyb.rest_fallbacks(), 1);
    assert_eq!(rest_hits.load(Ordering::SeqCst), 1);
    let _ = srv.await;

    let mut bad_hedge = cfg.clone();
    bad_hedge.hedge.market.clear();
    let (p_ok, h_none) = build_shm_ports(&bad_hedge);
    assert!(p_ok.is_some() && h_none.is_none());
}
