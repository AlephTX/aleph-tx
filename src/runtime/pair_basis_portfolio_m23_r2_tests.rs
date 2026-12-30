//! Milestone 23 Round 2 live & shadow regression tests closing Orbit Carbon High Round 6 findings:
//! - `[P1-1]`: Dust L1 touch `>= exit_bp` with L2 depth `< exit_bp` strictly caps rotation-subsidized
//!   partial-tranche unwinding at `max_close_qty` (never unwinding full multi-clip inventory at a loss),
//!   while natural L2 depth `>= max_close_qty` wins unclipped at `pre_rotation_exit_bp`.
//! - `[P1-2]`: Multi-poll resting passive preemption revalidates fresh at cancel settlement — aborting
//!   with zero stale IOC loss and zero `cooldown_ms` lockout when the challenger vanishes or a sibling
//!   already frees cap & fills the challenger; single-poll `coord.step()` clears `pending_rotation_exit_override`.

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
    clip_usd: f64,
    max_notional_usd: f64,
    passive_wait_ms: u64,
) -> crate::strategy::pair_basis::PairBasisConfig {
    let mut cfg = test_cfg(
        pair_id,
        spec(VenueKind::TradeXyz, &format!("xyz:{sym}")),
        spec(VenueKind::Entropy, &format!("io:{sym}")),
    );
    cfg.dry_run = false;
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
) -> PortfolioTelemetry {
    let mut tele = PortfolioTelemetry::new_shadow(coords, caps, t0);
    let acct = VenueAccountState {
        equity_usd: 2_000.0,
        available_margin_usd: 2_000.0,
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
async fn m23_r2_p1_1_live_dust_l1_touch_caps_partial_tranche_and_natural_l2_wins_unclipped() {
    let t0 = 1_700_000_000_000_u64;
    let today = utc_day_from_ms(t0);
    let scope = OrderIdentityScope::portfolio("m23_r2_p1_1");

    // Build 3-clip incumbent (+3.0 / -3.0).
    let cfg = mk_cfg("s0_dust", "AAA", 100.0, 300.0, 0);
    let (p, h) = (
        SimVenuePort::new(cfg.primary.clone(), 1_000.0).unwrap(),
        SimVenuePort::new(cfg.hedge.clone(), 1_000.0).unwrap(),
    );
    for port in [&p, &h] {
        port.set_fast_book_max_age_ms(Some(5_000));
        for _ in 0..8 {
            port.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        }
    }
    let mut c =
        PairBasisCoordinator::new_for_portfolio(cfg, p, h, 2_000.0, today, None, scope).unwrap();
    for clip_i in 0..3_u64 {
        let ts = t0 + clip_i * 500;
        set_pair_books(&c, ts, ("99.78", "99.80"), ("99.98", "100.00"));
        assert!(matches!(
            c.step(ts, None, SessionRegime::UsRth).await.unwrap(),
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ));
    }
    assert_eq!(c.core().inv_primary(), dec("3.0"));

    // 1. Carbon High [P1-1] exact counterexample:
    //    L1 touch = +3.0 bp >= exit_bp (2.0), BUT L1 depth is sub-step dust (0.05 < 0.1),
    //    while L2 depth at 99.99 is -1.0 bp (< 2.0). With max_close_qty = Some(1.0) and
    //    target_exit_bp = -3.0, MUST unwind ONLY 1.0 unit (leaving +2.0 open!), NOT full 3.0!
    let t1 = t0 + 4_000;
    c.primary_port().set_book(NormalizedLegBook {
        source_ms: t1,
        receipt_ms: t1,
        bid_px: dec("100.03"),
        bid_sz: dec("0.05"),
        ask_px: dec("100.05"),
        ask_sz: dec("20"),
        bids: vec![(dec("100.03"), dec("0.05")), (dec("99.99"), dec("20"))],
        asks: vec![(dec("100.05"), dec("20"))],
    });
    c.hedge_port()
        .set_book(flat_book(t1, "99.98", "100.00", "20"));
    c.set_rotation_exit_override(Some(RotationExitOverride {
        target_exit_bp: -3.0,
        force_ioc: true,
        max_close_qty: Some(dec("1.0")),
    }));
    let out1 = c.step(t1, None, SessionRegime::UsRth).await.unwrap();
    c.set_rotation_exit_override(None);
    assert!(matches!(
        out1,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(
        c.core().inv_primary(),
        dec("2.0"),
        "dust L1 touch >= exit_bp must NOT drop max_close_qty and unwind all 3.0 units"
    );
    assert_eq!(c.metrics().cap_rotation_exits_emitted, 1);

    // 2. When genuine natural L2 depth (2.0 @ +3.0 bp) >= max_close_qty (1.0), natural exit wins
    //    unclipped (closes all 2.0!), restores last_eff_exit_bp = 2.0, and does NOT bump cap_rotation_exits_emitted!
    let t2 = t1 + 1_000;
    c.primary_port().set_book(NormalizedLegBook {
        source_ms: t2,
        receipt_ms: t2,
        bid_px: dec("100.03"),
        bid_sz: dec("2.0"),
        ask_px: dec("100.05"),
        ask_sz: dec("20"),
        bids: vec![(dec("100.03"), dec("2.0")), (dec("99.99"), dec("20"))],
        asks: vec![(dec("100.05"), dec("20"))],
    });
    c.hedge_port()
        .set_book(flat_book(t2, "99.98", "100.00", "20"));
    c.set_rotation_exit_override(Some(RotationExitOverride {
        target_exit_bp: -3.0,
        force_ioc: true,
        max_close_qty: Some(dec("1.0")),
    }));
    let out2 = c.step(t2, None, SessionRegime::UsRth).await.unwrap();
    c.set_rotation_exit_override(None);
    assert!(matches!(
        out2,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(c.core().inv_primary(), Decimal::ZERO);
    assert!((c.core().last_eff_exit_bp() - 2.0).abs() < 1e-9);
    assert_eq!(c.metrics().cap_rotation_exits_emitted, 1);
}

#[tokio::test]
async fn m23_r2_p1_2_live_multipoll_revalidates_vanished_challenger_and_direct_step_clears_override()
 {
    let t0 = 1_700_000_000_000_u64;
    let today = utc_day_from_ms(t0);
    let scope = OrderIdentityScope::portfolio("m23_r2_p1_2");
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };
    let dl = DailyLossGuard::open(None, 0.20, 4_000.0, today).unwrap();
    let pass = SlotPass::new(2);
    let pol = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 30_000,
            force_ioc: true,
            preempt_resting_passive_exit: true,
            ..Default::default()
        },
        ..Default::default()
    };

    let build_pair = |delay_polls: usize| async move {
        let mut cfg0 = mk_cfg("s0_nb", "AMD", 100.0, 100.0, 10_000);
        cfg0.exit_bp = 0.0;
        let (p0, h0) = (
            SimVenuePort::new(cfg0.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg0.hedge.clone(), 1_000.0).unwrap(),
        );
        p0.set_fast_book_max_age_ms(Some(5_000));
        h0.set_fast_book_max_age_ms(Some(5_000));
        p0.set_book(flat_book(t0, "99.78", "99.80", "20"));
        h0.set_book(flat_book(t0, "99.98", "100.00", "20"));
        p0.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        p0.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ZERO,
        });
        p0.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        for _ in 0..4 {
            h0.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        }
        let cfg1 = mk_cfg("s1_ch", "NVDA", 100.0, 100.0, 0);
        let (p1, h1) = (
            SimVenuePort::new(cfg1.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg1.hedge.clone(), 1_000.0).unwrap(),
        );
        for port in [&p1, &h1] {
            port.set_fast_book_max_age_ms(Some(5_000));
            port.set_book(flat_book(t0, "99.99", "100.00", "20"));
            for _ in 0..4 {
                port.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            }
        }
        let mut coords = vec![
            PairBasisCoordinator::new_for_portfolio(cfg0, p0, h0, 2_000.0, today, None, scope)
                .unwrap(),
            PairBasisCoordinator::new_for_portfolio(cfg1, p1, h1, 2_000.0, today, None, scope)
                .unwrap(),
        ];
        assert!(matches!(
            coords[0]
                .step(t0, None, SessionRegime::OffHours)
                .await
                .unwrap(),
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ));
        let t_rest = t0 + 4_000;
        set_pair_books(
            &coords[0],
            t_rest,
            ("100.00", "100.02"),
            ("99.98", "100.00"),
        );
        assert!(matches!(
            coords[0]
                .step(t_rest, None, SessionRegime::OffHours)
                .await
                .unwrap(),
            PairStepOutcome::Hold { reason } if reason == "passive_exit_resting"
        ));
        if delay_polls > 0 {
            coords[0]
                .primary_port()
                .set_cancel_settle_delay_polls(delay_polls);
        }
        coords
    };

    // Case A: Challenger spikes at T0 -> multi-poll cancel starts -> Challenger vanishes to 0 bp at T1!
    // Slot 0 MUST NOT fire a stale -2 bp IOC exit at T1, and cooldown_ms MUST NOT be armed!
    let mut coords = build_pair(1).await;
    let tele = mk_telemetry(&coords, caps, t0);
    let t_rot = t0 + 6_500;
    set_pair_books(&coords[0], t_rot, ("99.98", "100.02"), ("99.98", "100.00"));
    set_pair_books(&coords[1], t_rot, ("99.78", "99.80"), ("99.98", "100.00"));
    let mut rot = PortfolioRotationState::new(2);
    let clock = StepClock::new(t_rot);
    let _ = run_tick(&mut coords, &pass, &tele, &dl, caps, pol, &mut rot, &clock).await;
    assert_eq!(coords[0].metrics().cap_rotation_passive_preempts, 1);
    assert!(coords[0].has_active_passive_exit());

    // T1: Challenger edge vanishes to 0 bp while Slot 0 stays at -2 bp (below exit_bp=0).
    let t1 = t_rot + 50;
    clock.set(t1);
    set_pair_books(&coords[0], t1, ("99.98", "100.02"), ("99.98", "100.00"));
    set_pair_books(&coords[1], t1, ("99.99", "100.00"), ("99.99", "100.01"));
    let _ = run_tick(&mut coords, &pass, &tele, &dl, caps, pol, &mut rot, &clock).await;
    assert!(!coords[0].has_active_passive_exit());
    assert_eq!(
        coords[0].core().inv_primary(),
        dec("1.0"),
        "vanished challenger at T1 must NOT trigger stale negative-edge IOC exit"
    );
    assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 0);
    assert!(!rot.is_reentry_blocked(0, t1));

    // T2 (inside 30_000ms cooldown): Challenger returns -> fresh rotation succeeds immediately!
    let t2 = t_rot + 500;
    clock.set(t2);
    set_pair_books(&coords[0], t2, ("99.98", "100.02"), ("99.98", "100.00"));
    set_pair_books(&coords[1], t2, ("99.78", "99.80"), ("99.98", "100.00"));
    let outs2 = run_tick(&mut coords, &pass, &tele, &dl, caps, pol, &mut rot, &clock).await;
    assert!(matches!(
        outs2.iter().find(|(i, _)| *i == 0).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(matches!(
        outs2.iter().find(|(i, _)| *i == 1).unwrap().1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 1);

    // Case B: Direct coord.step() on single-poll passive preempt clears pending_rotation_exit_override
    // so a subsequent unrelated tick never sees a leaked override!
    let mut direct = build_pair(0).await;
    let c0 = &mut direct[0];
    set_pair_books(c0, t_rot, ("99.98", "100.02"), ("99.98", "100.00"));
    c0.set_rotation_exit_override(Some(RotationExitOverride {
        target_exit_bp: -5.0,
        force_ioc: true,
        max_close_qty: None,
    }));
    let out = c0.step(t_rot, None, SessionRegime::OffHours).await.unwrap();
    assert!(matches!(
        out,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(c0.metrics().cap_rotation_passive_preempts, 1);
    assert_eq!(c0.metrics().cap_rotation_exits_emitted, 1);
    // Re-enter and step WITHOUT setting override -> must NOT exit on -2 bp (< exit_bp 0.0)!
    c0.primary_port()
        .push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    c0.hedge_port()
        .push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let t_re = t_rot + 500;
    set_pair_books(c0, t_re, ("99.78", "99.80"), ("99.98", "100.00"));
    assert!(matches!(
        c0.step(t_re, None, SessionRegime::OffHours).await.unwrap(),
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let t_chk = t_re + 500;
    set_pair_books(c0, t_chk, ("99.98", "100.02"), ("99.98", "100.00"));
    let hold = c0.step(t_chk, None, SessionRegime::OffHours).await.unwrap();
    assert!(
        matches!(hold, PairStepOutcome::Hold { .. }),
        "pending_rotation_exit_override leaked across direct coord.step(): got {hold:?}"
    );
    assert_eq!(c0.metrics().cap_rotation_exits_emitted, 1);
}
