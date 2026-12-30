//! Milestone 22 live & shadow portfolio regression tests covering:
//! - Pillar 22A: saturated portfolio gross-cap & shared-venue-cap opportunity-cost rotation,
//!   unrelated-venue shielding, intra-window margin release, dwell & cooldown anti-churn,
//!   FX-untrusted (`parity_fallback`) block, residual exemption, `ExitGuard` pre-dispatch abort,
//!   and shadow sweep integration.
//! - Pillar 22B: `PairBasisMetrics` (`imminent_funding_exits_emitted`,
//!   `imminent_funding_passive_preempts` blocking + non-blocking, `cap_rotation_exits_emitted`)
//!   and `PortfolioShadowReport` summary totals.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{
    PortfolioFlatRankingMode, PortfolioLoopPolicy, PortfolioNotionalCapBasis, PortfolioRiskCaps,
};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueLegFundingSample, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::{
    FundingSettlementConfig, ImminentFundingExitConfig, NormalizedLegBook,
};
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    EntryGateDecision, FxQuote, OrderIdentityScope, PairBasisConfig, PairBasisCoordinator,
    PairStepOutcome,
    test_support::{test_cfg, test_spec},
};
use aleph_domain::Clock;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
struct StepClock(Arc<AtomicU64>);
impl StepClock {
    fn new(ms: u64) -> Self {
        Self(Arc::new(AtomicU64::new(ms)))
    }
    fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}
impl Clock for StepClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    fn now_unix_ns(&self) -> u64 {
        self.now_unix_ms().saturating_mul(1_000_000)
    }
    fn now_monotonic_ns(&self) -> aleph_domain::MonotonicNs {
        aleph_domain::MonotonicNs(self.now_unix_ns())
    }
}

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn spec(venue: VenueKind, market: &str, ccy: &str) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.settlement_currency = Some(ccy.to_owned());
    s.taker_fee_bps = 0.0;
    s.maker_fee_bps = 0.0;
    s.step_size = dec("0.01");
    s.min_order_size = dec("0.01");
    s.min_order_notional_usd = 10.0;
    s
}

fn flat_book(now_ms: u64, bid: &str, ask: &str, sz: &str) -> NormalizedLegBook {
    let (b, a, s) = (dec(bid), dec(ask), dec(sz));
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: b,
        bid_sz: s,
        ask_px: a,
        ask_sz: s,
        bids: vec![(b, s)],
        asks: vec![(a, s)],
    }
}

fn mk_cfg(
    pair_id: &str,
    p: (VenueKind, &str, &str),
    h: (VenueKind, &str, &str),
    clip_usd: f64,
    dry_run: bool,
) -> PairBasisConfig {
    let mut cfg = test_cfg(pair_id, spec(p.0, p.1, p.2), spec(h.0, h.1, h.2));
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 2.0;
    cfg.max_entry_bp = 500.0;
    cfg.clip_usd = clip_usd;
    cfg.max_order_usd = clip_usd;
    cfg.max_notional_usd = clip_usd;
    cfg.max_total_notional_usd = clip_usd;
    cfg.slippage_bps = 15.0;
    cfg.dry_run = dry_run;
    cfg
}

fn mk_sim(s: VenueMarketSpec, eq: f64, book: NormalizedLegBook, fills: usize) -> SimVenuePort {
    let p = SimVenuePort::new(s, eq).expect("sim port");
    p.set_fast_book_max_age_ms(Some(5_000));
    p.set_book(book);
    for _ in 0..fills {
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    }
    p
}

fn set_acct(tele: &mut PortfolioTelemetry, venue: &'static str, eq: f64, avail: f64, obs_ms: u64) {
    tele.record_venue_account(
        venue,
        &VenueAccountState {
            equity_usd: eq,
            available_margin_usd: avail,
            position_qty: Decimal::ZERO,
            open_orders_count: 0,
            is_authoritative: true,
            observed_at_ms: obs_ms,
        },
    );
}

#[tokio::test]
async fn m22_live_saturated_portfolio_cap_rotates_stagnant_incumbent_and_funds_challenger() {
    let t0 = 1_798_470_000_000_u64;
    let today = utc_day_from_ms(t0);
    let scope = OrderIdentityScope::portfolio("m22_live_gross_rot");
    let clock = StepClock::new(t0);

    let cfg0 = mk_cfg(
        "s0_xyz_io",
        (VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
        (VenueKind::Entropy, "io:NVDA", "USDC"),
        100.0,
        false,
    );
    let cfg1 = mk_cfg(
        "s1_xyz_io",
        (VenueKind::TradeXyz, "xyz:TSLA", "USDC"),
        (VenueKind::Entropy, "io:TSLA", "USDC"),
        100.0,
        false,
    );
    let p0 = mk_sim(
        cfg0.primary.clone(),
        500.0,
        flat_book(t0, "99.98", "100.00", "10"),
        4,
    );
    let h0 = mk_sim(
        cfg0.hedge.clone(),
        500.0,
        flat_book(t0, "100.20", "100.22", "10"),
        4,
    );
    let p1 = mk_sim(
        cfg1.primary.clone(),
        500.0,
        flat_book(t0, "99.99", "100.00", "10"),
        4,
    );
    let h1 = mk_sim(
        cfg1.hedge.clone(),
        500.0,
        flat_book(t0, "100.00", "100.01", "10"),
        4,
    );

    let mut coords = vec![
        PairBasisCoordinator::new_for_portfolio(cfg0, p0, h0, 1_000.0, today, None, scope).unwrap(),
        PairBasisCoordinator::new_for_portfolio(cfg1, p1, h1, 1_000.0, today, None, scope).unwrap(),
    ];
    let mut tele = PortfolioTelemetry::from_env("m22_live_gross_rot", t0);
    set_acct(&mut tele, "trade_xyz", 500.0, 500.0, t0);
    set_acct(&mut tele, "entropy", 500.0, 500.0, t0);
    tele.finalize_session_start();
    let dl = DailyLossGuard::open(None, 0.20, 1_000.0, today).unwrap();
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0, // saturated by 1 full $100 slot
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };
    let retry = vec![0_u64; 2];

    // Step 1 (t0): Slot 0 enters $100 Long Primary / Short Hedge.
    let out0 = coords[0]
        .step(t0, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        out0,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));

    let pol_off = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        ..PortfolioLoopPolicy::default()
    };
    let pol_on = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 10.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 30_000,
            force_ioc: true,
            ..Default::default()
        },
        ..PortfolioLoopPolicy::default()
    };
    let mut rot_state = PortfolioRotationState::new(2);
    let mut no_fx = |_: &str, _: &str, _: u64| None::<FxQuote>;

    // Step 2 (t0 + 2000 < 5000ms dwell): Slot 0 stagnant -1 bp close, Slot 1 prints +20 bp -> dwell blocks!
    let t_young = t0 + 2_000;
    coords[0]
        .primary_port()
        .set_book(flat_book(t_young, "99.99", "100.01", "10"));
    coords[0]
        .hedge_port()
        .set_book(flat_book(t_young, "99.98", "100.00", "10"));
    coords[1]
        .primary_port()
        .set_book(flat_book(t_young, "99.98", "100.00", "10"));
    coords[1]
        .hedge_port()
        .set_book(flat_book(t_young, "100.20", "100.22", "10"));
    assert!(
        rot_state
            .plan_tick(
                &coords, &tele, &dl, caps, pol_on, &retry, t_young, &mut no_fx
            )
            .is_none(),
        "dwell guard must reject rotation before min_hold_dwell_ms"
    );

    // Step 3 (t0 + 10_000 >= 5000ms dwell): disabled policy returns None; enabled triggers rotation!
    let t_rot = t0 + 10_000;
    clock.set(t_rot);
    coords[0]
        .primary_port()
        .set_book(flat_book(t_rot, "99.99", "100.01", "10"));
    coords[0]
        .hedge_port()
        .set_book(flat_book(t_rot, "99.98", "100.00", "10"));
    coords[1]
        .primary_port()
        .set_book(flat_book(t_rot, "99.98", "100.00", "10"));
    coords[1]
        .hedge_port()
        .set_book(flat_book(t_rot, "100.20", "100.22", "10"));
    // Refresh Slot 0 valuation window at t_rot via a normal Hold tick before planning.
    let hold0 = coords[0]
        .step(t_rot, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(hold0, PairStepOutcome::Hold { .. }));

    assert!(
        rot_state
            .plan_tick(
                &coords, &tele, &dl, caps, pol_off, &retry, t_rot, &mut no_fx
            )
            .is_none(),
        "disabled cap_rotation must return None"
    );
    let dec = rot_state
        .plan_tick(&coords, &tele, &dl, caps, pol_on, &retry, t_rot, &mut no_fx)
        .expect("enabled cap_rotation must select Slot 0 -> Slot 1");
    assert_eq!(dec.incumbent_slot_idx, 0);
    assert_eq!(dec.challenger_slot_idx, 1);
    assert!(dec.force_ioc);
    // chal ~20 bp, min_gain=10 bp, eff_exit=2 bp -> target_exit_bp ~ -8.0 bp
    assert!(dec.target_exit_bp <= -7.5 && dec.target_exit_bp >= -8.5);

    // Execute Slot 0 rotation unwind -> emits cap_rotation_exits_emitted == 1 & flattens!
    coords[0].set_rotation_exit_override(Some(dec.to_exit_override()));
    let exit0 = coords[0]
        .step(t_rot, None, SessionRegime::UsRth)
        .await
        .unwrap();
    coords[0].set_rotation_exit_override(None);
    assert!(matches!(
        exit0,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 1);
    assert!(!coords[0].has_open_position());
    rot_state.record_rotation(0, t_rot, pol_on.cap_rotation.cooldown_ms);
    assert!(rot_state.is_reentry_blocked(0, t_rot + 5_000));
    assert!(!rot_state.is_reentry_blocked(0, t_rot + 30_000));

    // Freed cap now admits Slot 1 immediately!
    let sib1 = SiblingBudgetSnapshot::capture_with_mode(&coords, 1, "trade_xyz", "entropy", false);
    let gate1 = tele.resolve_entry_budget_with_policy_and_deductions(
        sib1,
        coords[1].slot_valuation(),
        t_rot,
        100.0,
        10.0,
        ("trade_xyz", "entropy"),
        (0.0, 0.0),
        (0.0, 0.0),
        caps,
        pol_on,
        None,
    );
    assert!(!matches!(gate1, EntryGateDecision::Block(_)));
    let enter1 = coords[1]
        .step(t_rot, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        enter1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coords[1].metrics().executed_entries, 1);
}

#[tokio::test]
async fn m22_live_shared_venue_cap_protects_unrelated_incumbent_and_rotates_shared_venue() {
    let t0 = 1_798_470_000_000_u64;
    let today = utc_day_from_ms(t0);
    let scope = OrderIdentityScope::portfolio("m22_live_venue_rot");

    // Slot 0: Arcus <-> TradeXyz (unrelated to Entropy), Slot 1: TradeXyz <-> Entropy (shares Entropy),
    // Slot 2: Bulk <-> Entropy (challenger blocked ONLY by Entropy cap!).
    let cfg0 = mk_cfg(
        "s0_arcus_xyz",
        (VenueKind::Arcus, "NVDA-USD", "USDC"),
        (VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
        100.0,
        false,
    );
    let cfg1 = mk_cfg(
        "s1_xyz_io",
        (VenueKind::TradeXyz, "xyz:TSLA", "USDC"),
        (VenueKind::Entropy, "io:TSLA", "USDC"),
        100.0,
        false,
    );
    let cfg2 = mk_cfg(
        "s2_bulk_io",
        (VenueKind::Bulk, "AAPL-USD", "USDC"),
        (VenueKind::Entropy, "io:AAPL", "USDC"),
        100.0,
        false,
    );
    let mut coords = vec![
        PairBasisCoordinator::new_for_portfolio(
            cfg0.clone(),
            mk_sim(
                cfg0.primary,
                500.0,
                flat_book(t0, "99.98", "100.00", "10"),
                4,
            ),
            mk_sim(
                cfg0.hedge,
                500.0,
                flat_book(t0, "100.20", "100.22", "10"),
                4,
            ),
            1_000.0,
            today,
            None,
            scope,
        )
        .unwrap(),
        PairBasisCoordinator::new_for_portfolio(
            cfg1.clone(),
            mk_sim(
                cfg1.primary,
                500.0,
                flat_book(t0, "99.98", "100.00", "10"),
                4,
            ),
            mk_sim(
                cfg1.hedge,
                100.0,
                flat_book(t0, "100.20", "100.22", "10"),
                4,
            ),
            1_000.0,
            today,
            None,
            scope,
        )
        .unwrap(),
        PairBasisCoordinator::new_for_portfolio(
            cfg2.clone(),
            mk_sim(
                cfg2.primary,
                500.0,
                flat_book(t0, "99.99", "100.00", "10"),
                4,
            ),
            mk_sim(
                cfg2.hedge,
                100.0,
                flat_book(t0, "100.00", "100.01", "10"),
                4,
            ),
            1_000.0,
            today,
            None,
            scope,
        )
        .unwrap(),
    ];
    let _ = coords[0]
        .step(t0, None, SessionRegime::UsRth)
        .await
        .unwrap();
    let _ = coords[1]
        .step(t0, None, SessionRegime::UsRth)
        .await
        .unwrap();

    let mut tele = PortfolioTelemetry::from_env("m22_live_venue_rot", t0);
    set_acct(&mut tele, "arcus", 500.0, 500.0, t0);
    set_acct(&mut tele, "trade_xyz", 500.0, 500.0, t0);
    set_acct(&mut tele, "bulk", 500.0, 500.0, t0);
    set_acct(&mut tele, "entropy", 100.0, 100.0, t0); // saturates at $100 @ 1.0x leverage
    tele.finalize_session_start();
    let dl = DailyLossGuard::open(None, 0.20, 1_600.0, today).unwrap();
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 1_000.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 1.0,
    };
    let pol = PortfolioLoopPolicy {
        flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 30_000,
            force_ioc: true,
            ..Default::default()
        },
        ..PortfolioLoopPolicy::default()
    };

    let t1 = t0 + 10_000;
    // Slot 0 has +1.0 bp close (cheaper!), Slot 1 has -1.0 bp close (shares Entropy!), Slot 2 prints +20 bp!
    coords[0]
        .primary_port()
        .set_book(flat_book(t1, "100.01", "100.03", "10"));
    coords[0]
        .hedge_port()
        .set_book(flat_book(t1, "99.98", "100.00", "10"));
    coords[1]
        .primary_port()
        .set_book(flat_book(t1, "99.99", "100.01", "10"));
    coords[1]
        .hedge_port()
        .set_book(flat_book(t1, "99.98", "100.00", "10"));
    coords[2]
        .primary_port()
        .set_book(flat_book(t1, "99.98", "100.00", "10"));
    coords[2]
        .hedge_port()
        .set_book(flat_book(t1, "100.20", "100.22", "10"));
    let _ = coords[0]
        .step(t1, None, SessionRegime::UsRth)
        .await
        .unwrap();
    let _ = coords[1]
        .step(t1, None, SessionRegime::UsRth)
        .await
        .unwrap();

    let rot_state = PortfolioRotationState::new(3);
    let mut no_fx = |_: &str, _: &str, _: u64| None::<FxQuote>;
    let dec = rot_state
        .plan_tick(&coords, &tele, &dl, caps, pol, &[0; 3], t1, &mut no_fx)
        .expect("must rotate Slot 1 sharing saturated Entropy venue");
    assert_eq!(
        dec.incumbent_slot_idx, 1,
        "must NEVER pick unrelated Arcus<->TradeXyz Slot 0"
    );
    assert_eq!(dec.challenger_slot_idx, 2);
}

#[tokio::test]
async fn m22_live_rotation_respects_fx_untrusted_exit_guard_and_surfaces_p22b_metrics() {
    let t0 = 1_798_470_000_000_u64;
    let today = utc_day_from_ms(t0);
    let scope = OrderIdentityScope::portfolio("m22_fx_and_p22b");

    // 1. Cross-stablecoin incumbent with missing FX (parity_fallback): rotation blocked fail-closed!
    let cfg_fx = mk_cfg(
        "s0_arcus_usdg",
        (VenueKind::Arcus, "NVDA-USD", "USDG"),
        (VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
        100.0,
        false,
    );
    let mut c_fx = PairBasisCoordinator::new_for_portfolio(
        cfg_fx.clone(),
        mk_sim(
            cfg_fx.primary,
            500.0,
            flat_book(t0, "99.98", "100.00", "10"),
            4,
        ),
        mk_sim(
            cfg_fx.hedge,
            500.0,
            flat_book(t0, "100.20", "100.22", "10"),
            4,
        ),
        1_000.0,
        today,
        None,
        scope,
    )
    .unwrap();
    let fx_ok = Some(FxQuote::new(1.0, 1.0, t0));
    assert!(matches!(
        c_fx.step(t0, fx_ok, SessionRegime::UsRth).await.unwrap(),
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let t1 = t0 + 10_000;
    c_fx.primary_port()
        .set_book(flat_book(t1, "99.99", "100.01", "10"));
    c_fx.hedge_port()
        .set_book(flat_book(t1, "99.98", "100.00", "10"));
    c_fx.set_rotation_exit_override(Some(
        crate::strategy::basis_rotation::RotationExitOverride {
            target_exit_bp: -5.0,
            force_ioc: true,
            max_close_qty: None,
        },
    ));
    let hold_fx = c_fx.step(t1, None, SessionRegime::UsRth).await.unwrap();
    c_fx.set_rotation_exit_override(None);
    assert!(
        matches!(&hold_fx, PairStepOutcome::Hold { reason } if reason == "voluntary_exit_fx_untrusted"),
        "expected voluntary_exit_fx_untrusted, got {hold_fx:?}"
    );
    assert_eq!(c_fx.metrics().cap_rotation_exits_emitted, 0);

    // 2. Pillar 22B: Non-blocking passive exit preempted by imminent adverse funding surfaces
    //    both `imminent_funding_passive_preempts == 1` and `imminent_funding_exits_emitted == 1`
    //    AND propagates into `PortfolioShadowReport` totals.
    let settle_ms = t0 + 20_000;
    let mut cfg_nb = mk_cfg(
        "s0_im_preempt",
        (VenueKind::TradeXyz, "xyz:AMD", "USDC"),
        (VenueKind::Entropy, "io:AMD", "USDC"),
        100.0,
        false,
    );
    cfg_nb.exit_bp = 0.0;
    cfg_nb.passive_exit_wait_ms = 10_000;
    cfg_nb.non_blocking_passive_supervision = true;
    cfg_nb.market_meta.funding_settlement = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 2_000,
        adverse_funding_block_bps: 1.0,
        funding_exit_weight: 0.0,
        max_exit_bp_adjust: 0.0,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 5_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 2.0,
            exit_edge_floor_bps: -15.0,
            force_ioc: true,
        },
    };
    let p_nb = SimVenuePort::new(cfg_nb.primary.clone(), 500.0).unwrap();
    p_nb.set_fast_book_max_age_ms(Some(5_000));
    p_nb.set_book(flat_book(t0, "99.98", "100.00", "10"));
    // Entry fill, then resting PostOnly exit, then IOC escape fill after preemption!
    p_nb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    p_nb.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    p_nb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let h_nb = mk_sim(
        cfg_nb.hedge.clone(),
        500.0,
        flat_book(t0, "100.20", "100.22", "10"),
        4,
    );
    let mut c_nb =
        PairBasisCoordinator::new_for_portfolio(cfg_nb, p_nb, h_nb, 1_000.0, today, None, scope)
            .unwrap();
    assert!(matches!(
        c_nb.step(t0, None, SessionRegime::OffHours).await.unwrap(),
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));

    // Outside horizon (settle_ms - 8000): crossing close edge = 0.0 bp -> rests passive exit!
    let t_rest = settle_ms - 8_000;
    c_nb.primary_port()
        .set_book(flat_book(t_rest, "100.00", "100.02", "10"));
    c_nb.hedge_port()
        .set_book(flat_book(t_rest, "99.98", "100.00", "10"));
    let rest_out = c_nb
        .step(t_rest, None, SessionRegime::OffHours)
        .await
        .unwrap();
    assert!(
        matches!(&rest_out, PairStepOutcome::Hold { reason } if reason == "passive_exit_resting"),
        "expected passive_exit_resting, got {rest_out:?}"
    );
    assert!(c_nb.has_active_passive_exit());

    // Enter horizon (settle_ms - 3000) with +25 bp adverse Primary funding -> preempts & IOC-unwinds!
    let t_pre = settle_ms - 3_000;
    c_nb.primary_port()
        .set_book(flat_book(t_pre, "99.96", "99.98", "10"));
    c_nb.hedge_port()
        .set_book(flat_book(t_pre, "99.98", "100.00", "10"));
    c_nb.primary_port()
        .set_funding_sample(Some(VenueLegFundingSample {
            rate_bps_per_period: 25.0,
            period_ms: 3_600_000,
            next_settlement_ms: settle_ms,
            sampled_at_ms: t_pre,
        }));
    c_nb.hedge_port()
        .set_funding_sample(Some(VenueLegFundingSample {
            rate_bps_per_period: 0.0,
            period_ms: 3_600_000,
            next_settlement_ms: settle_ms,
            sampled_at_ms: t_pre,
        }));
    let pre_out = c_nb
        .step(t_pre, None, SessionRegime::OffHours)
        .await
        .unwrap();
    assert!(
        matches!(
            pre_out,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ),
        "expected immediate IOC exit after preemption, got {pre_out:?}"
    );
    assert_eq!(c_nb.metrics().imminent_funding_passive_preempts, 1);
    assert_eq!(c_nb.metrics().imminent_funding_exits_emitted, 1);

    // Verify PortfolioShadowReport rolls up all three Pillar 22B totals cleanly.
    let m_rot = PairBasisMetrics {
        cap_rotation_exits_emitted: 2,
        ..Default::default()
    };
    let rep = build_portfolio_shadow_report(
        "m22_p22b_shadow",
        10,
        "not_required",
        false,
        vec![
            PortfolioShadowSlotReport {
                pair_id: "slot0".into(),
                primary: "trade_xyz:xyz:AMD".into(),
                hedge: "entropy:io:AMD".into(),
                rt_taker_fee_bps: 0.0,
                best_edge_bp: 5.0,
                fx_block_reasons: BTreeMap::new(),
                last_fx_block_reason: None,
                budget_block_reasons: BTreeMap::new(),
                metrics: c_nb.metrics().clone(),
                primary_shm_hits: 0,
                primary_rest_fallbacks: 0,
                hedge_shm_hits: 0,
                hedge_rest_fallbacks: 0,
            },
            PortfolioShadowSlotReport {
                pair_id: "slot1".into(),
                primary: "trade_xyz:xyz:NVDA".into(),
                hedge: "entropy:io:NVDA".into(),
                rt_taker_fee_bps: 0.0,
                best_edge_bp: 10.0,
                fx_block_reasons: BTreeMap::new(),
                last_fx_block_reason: None,
                budget_block_reasons: BTreeMap::new(),
                metrics: m_rot,
                primary_shm_hits: 0,
                primary_rest_fallbacks: 0,
                hedge_shm_hits: 0,
                hedge_rest_fallbacks: 0,
            },
        ],
    );
    assert_eq!(rep.total_imminent_funding_exits_emitted, 1);
    assert_eq!(rep.total_imminent_funding_passive_preempts, 1);
    assert_eq!(rep.total_cap_rotation_exits_emitted, 2);
}
