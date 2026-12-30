//! Milestone 23 live & shadow portfolio regression tests covering:
//! - Pillar 23A: opt-in partial-tranche incumbent ladder rotation (`allow_partial_tranche`) in
//!   live and shadow sweeps, plus mandatory-exit (`timed_out` & natural convergence) immunity.
//! - Pillar 23B: opt-in non-blocking resting passive exit preemption (`preempt_resting_passive_exit`)
//!   covering single-poll cancel + immediate IOC exit, multi-poll delayed cancel + post-cancel
//!   blowout abort with zero `cooldown_ms` lockout, maker fill-on-cancel challenger promotion
//!   without duplicate IOC, and `PortfolioShadowReport::total_cap_rotation_passive_preempts`.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{
    PortfolioFlatRankingMode, PortfolioLoopPolicy, PortfolioNotionalCapBasis, PortfolioRiskCaps,
};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::basis_rotation::{CapRotationConfig, RotationExitOverride};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    FxQuote, OrderIdentityScope, PairBasisCoordinator, PairStepOutcome,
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

fn spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.settlement_currency = Some("USDC".to_owned());
    s.taker_fee_bps = 0.0;
    s.maker_fee_bps = 0.0;
    s.step_size = dec("0.1");
    s.min_order_size = dec("0.1");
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
    sym: &str,
    dry_run: bool,
    clip_usd: f64,
    max_notional_usd: f64,
    passive_wait_ms: u64,
) -> crate::strategy::pair_basis::PairBasisConfig {
    let mut cfg = test_cfg(
        pair_id,
        spec(VenueKind::TradeXyz, &format!("xyz:{sym}")),
        spec(VenueKind::Entropy, &format!("io:{sym}")),
    );
    cfg.dry_run = dry_run;
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 2.0;
    cfg.max_entry_bp = 500.0;
    cfg.persist_ms = 0;
    cfg.clip_usd = clip_usd;
    cfg.max_notional_usd = max_notional_usd;
    cfg.max_order_usd = max_notional_usd * 1.1;
    cfg.max_total_notional_usd = max_notional_usd;
    cfg.slippage_bps = 15.0;
    cfg.post_trade_refresh_lock = false;
    cfg.passive_exit_wait_ms = passive_wait_ms;
    cfg.non_blocking_passive_supervision = passive_wait_ms > 0;
    cfg
}

fn build_coord(
    cfg: crate::strategy::pair_basis::PairBasisConfig,
    t0: u64,
    p_px: (&str, &str),
    h_px: (&str, &str),
    fills: usize,
    scope: OrderIdentityScope<'_>,
) -> PairBasisCoordinator<SimVenuePort, SimVenuePort> {
    let (p, h) = (
        SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap(),
        SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap(),
    );
    for (port, px) in [(&p, p_px), (&h, h_px)] {
        port.set_fast_book_max_age_ms(Some(5_000));
        port.set_book(flat_book(t0, px.0, px.1, "20"));
        for _ in 0..fills {
            port.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        }
    }
    PairBasisCoordinator::new_for_portfolio(cfg, p, h, 1_000.0, utc_day_from_ms(t0), None, scope)
        .unwrap()
}

fn set_pair_books(
    coord: &PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    ts: u64,
    p_px: (&str, &str),
    h_px: (&str, &str),
) {
    coord
        .primary_port()
        .set_book(flat_book(ts, p_px.0, p_px.1, "20"));
    coord
        .hedge_port()
        .set_book(flat_book(ts, h_px.0, h_px.1, "20"));
}

fn mk_telemetry(
    coords: &[PairBasisCoordinator<SimVenuePort, SimVenuePort>],
    caps: PortfolioRiskCaps,
    t0: u64,
    equity_per_venue: f64,
) -> PortfolioTelemetry {
    let mut tele = PortfolioTelemetry::new_shadow(coords, caps, t0);
    let acct = VenueAccountState {
        equity_usd: equity_per_venue,
        available_margin_usd: equity_per_venue,
        position_qty: Decimal::ZERO,
        open_orders_count: 0,
        observed_at_ms: t0,
        is_authoritative: true,
    };
    for venue in ["trade_xyz", "entropy"] {
        tele.record_venue_account(venue, &acct);
    }
    tele.finalize_session_start();
    tele
}

#[allow(clippy::too_many_arguments)]
async fn run_tick(
    coords: &mut [PairBasisCoordinator<SimVenuePort, SimVenuePort>],
    pass: &SlotPass,
    tele: &PortfolioTelemetry,
    dl: &DailyLossGuard,
    caps: PortfolioRiskCaps,
    pol: PortfolioLoopPolicy,
    rot: &mut PortfolioRotationState,
    clock: &StepClock,
) -> Vec<(usize, PairStepOutcome)> {
    let mut no_fx = |_: &str, _: &str, _: u64| None::<FxQuote>;
    let mut fxb = vec![BTreeMap::new(); coords.len()];
    let mut lfx = vec![None; coords.len()];
    let mut budb = vec![BTreeMap::new(); coords.len()];
    step_portfolio_shadow_tick_with_rotation(
        coords,
        pass,
        tele,
        dl,
        caps,
        pol,
        &vec![0; coords.len()],
        rot,
        clock,
        &mut no_fx,
        &mut fxb,
        &mut lfx,
        &mut budb,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn m23_p23a_live_shadow_partial_tranche_and_mandatory_exit_immunity() {
    let t0 = 1_700_000_000_000_u64;
    let today = utc_day_from_ms(t0);
    let scope = OrderIdentityScope::portfolio("m23_p23a");
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 300.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };

    // 1. Live multi-clip partial-tranche ladder rotation:
    //    Slot 0 accumulates 3 clips (+3.0 / -3.0 = $300 one-side, saturating $300 cap).
    //    Slot 1 spikes +15 bp -> blocked under allow_partial_tranche=false (1/3 dilution),
    //    unwinds ONLY 1.0 unit under allow_partial_tranche=true (leaving +2.0 open!) so Slot 1 enters $100!
    let mut coords = vec![
        build_coord(
            mk_cfg("s0_inc3", "AAA", false, 100.0, 300.0, 0),
            t0,
            ("99.78", "99.80"),
            ("99.98", "100.00"),
            6,
            scope,
        ),
        build_coord(
            mk_cfg("s1_chal", "BBB", false, 100.0, 100.0, 0),
            t0,
            ("99.99", "100.00"),
            ("99.99", "100.01"),
            4,
            scope,
        ),
    ];
    for clip_i in 0..3_u64 {
        let ts = t0 + clip_i * 500;
        set_pair_books(&coords[0], ts, ("99.78", "99.80"), ("99.98", "100.00"));
        assert!(matches!(
            coords[0]
                .step(ts, None, SessionRegime::UsRth)
                .await
                .unwrap(),
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ));
    }
    assert_eq!(coords[0].core().inv_primary(), dec("3.0"));
    assert_eq!(coords[0].core().inv_hedge(), dec("-3.0"));

    let tele = mk_telemetry(&coords, caps, t0, 1_000.0);
    let dl = DailyLossGuard::open(None, 0.20, 2_000.0, today).unwrap();
    // Refresh Slot 0 valuation within max_hedge_book_age_ms (5s) before t_rot = t0 + 8_000.
    let t_mid = t0 + 4_500;
    set_pair_books(&coords[0], t_mid, ("99.99", "100.01"), ("99.98", "100.00"));
    let _ = coords[0]
        .step(t_mid, None, SessionRegime::UsRth)
        .await
        .unwrap();
    let t_rot = t0 + 8_000;
    set_pair_books(&coords[0], t_rot, ("99.99", "100.01"), ("99.98", "100.00"));
    set_pair_books(&coords[1], t_rot, ("99.83", "99.85"), ("99.98", "100.00"));

    let pol_full = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 30_000,
            force_ioc: true,
            allow_partial_tranche: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pol_part = pol_full;
    pol_part.cap_rotation.allow_partial_tranche = true;

    let mut rot_state = PortfolioRotationState::new(2);
    let mut no_fx = |_: &str, _: &str, _: u64| None::<FxQuote>;
    assert!(
        rot_state
            .plan_tick(
                &coords,
                &tele,
                &dl,
                caps,
                pol_full,
                &[0, 0],
                t_rot,
                &mut no_fx
            )
            .is_none(),
        "allow_partial_tranche=false must reject $300-> $100 rotation on 1/3 dilution"
    );
    let dec_part = rot_state
        .plan_tick(
            &coords,
            &tele,
            &dl,
            caps,
            pol_part,
            &[0, 0],
            t_rot,
            &mut no_fx,
        )
        .expect("allow_partial_tranche=true must select minimal 1.0 tranche");
    assert_eq!(dec_part.incumbent_slot_idx, 0);
    assert_eq!(dec_part.challenger_slot_idx, 1);
    assert_eq!(dec_part.max_close_qty, Some(dec("1.0")));

    // Execute live sweep via shadow-tick runner (executes live PairStepOutcome::PairedExecuted on dry_run=false!).
    let pass = SlotPass::new(2);
    let clock = StepClock::new(t_rot);
    let outs = run_tick(
        &mut coords,
        &pass,
        &tele,
        &dl,
        caps,
        pol_part,
        &mut rot_state,
        &clock,
    )
    .await;
    assert!(matches!(
        outs.iter().find(|(i, _)| *i == 0).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(matches!(
        outs.iter().find(|(i, _)| *i == 1).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coords[0].core().inv_primary(), dec("2.0"));
    assert_eq!(coords[0].core().inv_hedge(), dec("-2.0"));
    assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 1);
    assert_eq!(coords[1].core().inv_primary(), dec("1.0"));
    assert_eq!(rot_state.active_challenger(t_rot), None);

    // 2. Shadow sweep (dry_run = true) virtual partial release:
    //    Slot 0 holds reconciled 3.0 clips ($300), emits ShadowSignal exit qty=1.0 -> releases $100
    //    virtual headroom so Slot 1 emits ShadowSignal enter qty=1.0 on the EXACT SAME sweep!
    let mut sh_coords = vec![
        build_coord(
            mk_cfg("sh0_inc3", "AAA", true, 100.0, 300.0, 0),
            t0,
            ("99.99", "100.01"),
            ("99.98", "100.00"),
            0,
            scope,
        ),
        build_coord(
            mk_cfg("sh1_chal", "BBB", true, 100.0, 100.0, 0),
            t0,
            ("99.98", "100.00"),
            ("100.15", "100.17"),
            0,
            scope,
        ),
    ];
    sh_coords[0].primary_port().set_position(dec("3.0"));
    sh_coords[0].hedge_port().set_position(dec("-3.0"));
    sh_coords[0].reconcile_from_venues(t0).await.unwrap();
    set_pair_books(
        &sh_coords[0],
        t_mid,
        ("99.99", "100.01"),
        ("99.98", "100.00"),
    );
    let _ = sh_coords[0]
        .step(t_mid, None, SessionRegime::UsRth)
        .await
        .unwrap();
    set_pair_books(
        &sh_coords[0],
        t_rot,
        ("99.99", "100.01"),
        ("99.98", "100.00"),
    );
    set_pair_books(
        &sh_coords[1],
        t_rot,
        ("99.83", "99.85"),
        ("99.98", "100.00"),
    );
    let sh_tele = mk_telemetry(&sh_coords, caps, t0, 1_000.0);
    let mut sh_rot = PortfolioRotationState::new(2);
    let sh_outs = run_tick(
        &mut sh_coords,
        &pass,
        &sh_tele,
        &dl,
        caps,
        pol_part,
        &mut sh_rot,
        &clock,
    )
    .await;
    assert!(matches!(
        sh_outs.iter().find(|(i, _)| *i == 0).unwrap().1,
        PairStepOutcome::ShadowSignal {
            action_kind: "exit_pair_ioc",
            qty: Some(q),
            ..
        } if q == dec("1.0")
    ));
    assert!(matches!(
        sh_outs.iter().find(|(i, _)| *i == 1).unwrap().1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            qty: Some(q),
            ..
        } if q == dec("1.0")
    ));

    // 3. Mandatory-exit & natural-convergence immunity:
    //    Even with rotation_exit_override.max_close_qty = Some(1.0), timed_out and natural exits
    //    MUST close the FULL 2.0 remaining position (never truncated to 1.0!).
    let t_nat = t_rot + 1_000;
    set_pair_books(&coords[0], t_nat, ("100.04", "100.06"), ("99.98", "100.00"));
    coords[0].set_rotation_exit_override(Some(RotationExitOverride {
        target_exit_bp: -5.0,
        force_ioc: true,
        max_close_qty: Some(dec("1.0")),
    }));
    let nat_out = coords[0]
        .step(t_nat, None, SessionRegime::UsRth)
        .await
        .unwrap();
    coords[0].set_rotation_exit_override(None);
    assert!(matches!(
        nat_out,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(
        coords[0].core().inv_primary(),
        Decimal::ZERO,
        "natural exit must close FULL position despite max_close_qty=Some(1.0)"
    );

    let mut cfg_to = mk_cfg("s_to", "CCC", false, 100.0, 300.0, 0);
    cfg_to.max_hold_ms = 60_000;
    let mut c_to = build_coord(
        cfg_to,
        t0,
        ("99.78", "99.80"),
        ("99.98", "100.00"),
        6,
        scope,
    );
    for clip_i in 0..2_u64 {
        let ts = t0 + clip_i * 500;
        set_pair_books(&c_to, ts, ("99.78", "99.80"), ("99.98", "100.00"));
        assert!(matches!(
            c_to.step(ts, None, SessionRegime::UsRth).await.unwrap(),
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ));
    }
    assert_eq!(c_to.core().inv_primary(), dec("2.0"));
    let t_expired = t0 + 61_000;
    set_pair_books(&c_to, t_expired, ("99.99", "100.01"), ("99.98", "100.00"));
    c_to.set_rotation_exit_override(Some(RotationExitOverride {
        target_exit_bp: -5.0,
        force_ioc: true,
        max_close_qty: Some(dec("1.0")),
    }));
    let to_out = c_to
        .step(t_expired, None, SessionRegime::UsRth)
        .await
        .unwrap();
    c_to.set_rotation_exit_override(None);
    assert!(matches!(
        to_out,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(
        c_to.core().inv_primary(),
        Decimal::ZERO,
        "timed_out exit must close FULL position despite max_close_qty=Some(1.0)"
    );
}

#[tokio::test]
async fn m23_p23b_live_resting_passive_exit_preemption_single_multi_abort_and_maker_fill() {
    let t0 = 1_700_000_000_000_u64;
    let today = utc_day_from_ms(t0);
    let scope = OrderIdentityScope::portfolio("m23_p23b");
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };
    let dl = DailyLossGuard::open(None, 0.20, 2_000.0, today).unwrap();
    let pass = SlotPass::new(2);
    let mut no_fx = |_: &str, _: &str, _: u64| None::<FxQuote>;

    let pol_off = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 30_000,
            force_ioc: true,
            preempt_resting_passive_exit: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pol_on = pol_off;
    pol_on.cap_rotation.preempt_resting_passive_exit = true;

    let t_rest = t0 + 4_000;
    let t_rot = t0 + 6_500;
    let prep_resting = |fill_on_cancel_ratio: Decimal, delay_polls: usize| async move {
        let mut cfg0 = mk_cfg("s0_nb", "AMD", false, 100.0, 100.0, 10_000);
        cfg0.exit_bp = 0.0;
        let p0 = SimVenuePort::new(cfg0.primary.clone(), 500.0).unwrap();
        let h0 = SimVenuePort::new(cfg0.hedge.clone(), 500.0).unwrap();
        p0.set_fast_book_max_age_ms(Some(5_000));
        h0.set_fast_book_max_age_ms(Some(5_000));
        p0.set_book(flat_book(t0, "99.78", "99.80", "20"));
        h0.set_book(flat_book(t0, "99.98", "100.00", "20"));
        p0.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        p0.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio,
        });
        p0.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        for _ in 0..4 {
            h0.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        }
        let mut coords = vec![
            PairBasisCoordinator::new_for_portfolio(cfg0, p0, h0, 1_000.0, today, None, scope)
                .unwrap(),
            build_coord(
                mk_cfg("s1_chal", "NVDA", false, 100.0, 100.0, 0),
                t0,
                ("99.99", "100.00"),
                ("99.99", "100.01"),
                4,
                scope,
            ),
        ];
        assert!(matches!(
            coords[0]
                .step(t0, None, SessionRegime::OffHours)
                .await
                .unwrap(),
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ));
        assert_eq!(coords[0].core().inv_primary(), dec("1.0"));
        set_pair_books(
            &coords[0],
            t_rest,
            ("100.00", "100.02"),
            ("99.98", "100.00"),
        );
        let rest_out = coords[0]
            .step(t_rest, None, SessionRegime::OffHours)
            .await
            .unwrap();
        assert!(
            matches!(&rest_out, PairStepOutcome::Hold { reason } if reason == "passive_exit_resting")
        );
        assert!(coords[0].has_active_passive_exit());
        if delay_polls > 0 {
            coords[0]
                .primary_port()
                .set_cancel_settle_delay_polls(delay_polls);
        }
        let tele = mk_telemetry(&coords, caps, t0, 1_000.0);
        set_pair_books(&coords[0], t_rot, ("99.98", "100.02"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t_rot, ("99.78", "99.80"), ("99.98", "100.00"));
        (coords, tele)
    };

    // Subtest A: Single-poll cancel + immediate IOC rotation on the SAME tick + challenger entry!
    let (mut coords_a, tele_a) = prep_resting(Decimal::ZERO, 0).await;
    let mut rot_a = PortfolioRotationState::new(2);
    assert!(
        rot_a
            .plan_tick(
                &coords_a,
                &tele_a,
                &dl,
                caps,
                pol_off,
                &[0, 0],
                t_rot,
                &mut no_fx
            )
            .is_none(),
        "preempt_resting_passive_exit=false must ignore resting passive incumbent"
    );
    let clock_a = StepClock::new(t_rot);
    let outs_a = run_tick(
        &mut coords_a,
        &pass,
        &tele_a,
        &dl,
        caps,
        pol_on,
        &mut rot_a,
        &clock_a,
    )
    .await;
    assert!(matches!(
        outs_a.iter().find(|(i, _)| *i == 0).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(matches!(
        outs_a.iter().find(|(i, _)| *i == 1).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coords_a[0].metrics().cap_rotation_passive_preempts, 1);
    assert_eq!(coords_a[0].metrics().cap_rotation_exits_emitted, 1);
    assert_eq!(coords_a[0].core().inv_primary(), Decimal::ZERO);
    assert_eq!(coords_a[1].core().inv_primary(), dec("1.0"));

    // Verify PortfolioShadowReport aggregates total_cap_rotation_passive_preempts cleanly.
    let rep = build_portfolio_shadow_report(
        "m23_p23b_rep",
        10,
        "not_required",
        false,
        vec![PortfolioShadowSlotReport {
            pair_id: "s0_nb".into(),
            primary: "tradexyz:xyz:AMD".into(),
            hedge: "entropy:io:AMD".into(),
            rt_taker_fee_bps: 0.0,
            best_edge_bp: 10.0,
            fx_block_reasons: BTreeMap::new(),
            last_fx_block_reason: None,
            budget_block_reasons: BTreeMap::new(),
            metrics: coords_a[0].metrics().clone(),
            primary_shm_hits: 0,
            primary_rest_fallbacks: 0,
            hedge_shm_hits: 0,
            hedge_rest_fallbacks: 0,
        }],
    );
    assert_eq!(rep.total_cap_rotation_passive_preempts, 1);
    assert_eq!(rep.total_cap_rotation_exits_emitted, 1);

    // Subtest B: Multi-poll delayed cancel + post-cancel blowout abort -> ZERO cooldown_ms lockout!
    let (mut coords_b, tele_b) = prep_resting(Decimal::ZERO, 1).await;
    let mut rot_b = PortfolioRotationState::new(2);
    let clock_b = StepClock::new(t_rot);
    let _ = run_tick(
        &mut coords_b,
        &pass,
        &tele_b,
        &dl,
        caps,
        pol_on,
        &mut rot_b,
        &clock_b,
    )
    .await;
    assert_eq!(coords_b[0].metrics().cap_rotation_passive_preempts, 1);
    assert!(coords_b[0].has_active_passive_exit());
    assert!(
        rot_b
            .plan_tick(
                &coords_b,
                &tele_b,
                &dl,
                caps,
                pol_on,
                &[0, 0],
                t_rot + 20,
                &mut no_fx
            )
            .is_none(),
        "in-flight passive preempt must suppress concurrent second rotation"
    );

    // Tick T1: spread blows out to -30 bp before cancel settles -> IOC is declined -> NO cooldown lockout!
    let t_t1 = t_rot + 50;
    clock_b.set(t_t1);
    set_pair_books(&coords_b[0], t_t1, ("99.70", "99.72"), ("99.98", "100.00"));
    set_pair_books(&coords_b[1], t_t1, ("99.78", "99.80"), ("99.98", "100.00"));
    let _ = run_tick(
        &mut coords_b,
        &pass,
        &tele_b,
        &dl,
        caps,
        pol_on,
        &mut rot_b,
        &clock_b,
    )
    .await;
    assert!(!coords_b[0].has_active_passive_exit());
    assert_eq!(coords_b[0].metrics().cap_rotation_passive_preempts, 1);
    assert_eq!(coords_b[0].metrics().cap_rotation_exits_emitted, 0);
    assert!(!rot_b.is_reentry_blocked(0, t_t1));

    // Tick T2 (well inside 30_000ms cooldown): Slot 0 recovers to -2 bp -> rotates immediately!
    let t_t2 = t_rot + 1_000;
    clock_b.set(t_t2);
    set_pair_books(&coords_b[0], t_t2, ("99.98", "100.02"), ("99.98", "100.00"));
    set_pair_books(&coords_b[1], t_t2, ("99.78", "99.80"), ("99.98", "100.00"));
    let outs_b2 = run_tick(
        &mut coords_b,
        &pass,
        &tele_b,
        &dl,
        caps,
        pol_on,
        &mut rot_b,
        &clock_b,
    )
    .await;
    assert!(matches!(
        outs_b2.iter().find(|(i, _)| *i == 0).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(matches!(
        outs_b2.iter().find(|(i, _)| *i == 1).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coords_b[0].metrics().cap_rotation_exits_emitted, 1);

    // Subtest C: Maker fill-on-cancel promotes challenger without emitting a duplicate IOC exit!
    let (mut coords_c, tele_c) = prep_resting(Decimal::ONE, 0).await;
    let mut rot_c = PortfolioRotationState::new(2);
    let clock_c = StepClock::new(t_rot);
    let outs_c = run_tick(
        &mut coords_c,
        &pass,
        &tele_c,
        &dl,
        caps,
        pol_on,
        &mut rot_c,
        &clock_c,
    )
    .await;
    assert!(matches!(
        outs_c.iter().find(|(i, _)| *i == 0).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(matches!(
        outs_c.iter().find(|(i, _)| *i == 1).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coords_c[0].metrics().cap_rotation_passive_preempts, 1);
    assert_eq!(
        coords_c[0].metrics().cap_rotation_exits_emitted,
        0,
        "maker fill-on-cancel must NOT emit a duplicate IOC exit"
    );
    assert!(rot_c.is_reentry_blocked(0, t_rot));
}
