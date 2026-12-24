//! Regression tests for `review-95a94a26` P1: persistent per-slot reconcile verification across
//! initial account read errors / shared-venue `429` deduplication skips and post-cooldown targeted
//! reconcile recovery.

use super::telemetry::{SiblingBudgetSnapshot, portfolio_notional_entry_block_reason};
use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{VenueAccountState, VenueKind, VenueMarketSpec};
use crate::strategy::pair_basis::test_support::{
    HookedPort, SimPortDelegate, test_book_cents as l1_book, test_cfg, test_spec,
};
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairStepOutcome,
};
use aleph_domain::VirtualClock;
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "pair_basis_portfolio_reconcile_e2e_tests.rs"]
mod e2e_tests;

const T0: u64 = 1_797_200_000_000;

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.step_size = Decimal::new(1, 2);
    s.min_order_size = Decimal::new(1, 2);
    s.min_order_notional_usd = 10.0;
    s
}

fn mk_pair_cfg(
    pair_id: &str,
    p_venue: VenueKind,
    p_mkt: &str,
    h_venue: VenueKind,
    h_mkt: &str,
) -> PairBasisConfig {
    let mut cfg = test_cfg(pair_id, mk_spec(p_venue, p_mkt), mk_spec(h_venue, h_mkt));
    cfg.entry_bp = 5.0;
    cfg.post_trade_refresh_lock = true;
    cfg.max_notional_usd = 80.0;
    cfg.max_order_usd = 50.0;
    cfg.max_total_notional_usd = 80.0;
    cfg
}

#[derive(Clone)]
struct FaultPortInner {
    sim: SimVenuePort,
    fail_msg: Arc<Mutex<Option<String>>>,
    fail_since_msg: Arc<Mutex<Option<String>>>,
    non_auth: Arc<AtomicBool>,
    since_calls: Arc<AtomicUsize>,
}

type FaultPort = HookedPort<FaultPortInner>;

impl FaultPort {
    fn new(sim: SimVenuePort) -> Self {
        HookedPort(FaultPortInner {
            sim,
            fail_msg: Arc::new(Mutex::new(None)),
            fail_since_msg: Arc::new(Mutex::new(None)),
            non_auth: Arc::new(AtomicBool::new(false)),
            since_calls: Arc::new(AtomicUsize::new(0)),
        })
    }
}

#[async_trait]
impl SimPortDelegate for FaultPortInner {
    fn sim(&self) -> &SimVenuePort {
        &self.sim
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        if let Some(msg) = self.fail_msg.lock().unwrap().clone() {
            anyhow::bail!(msg);
        }
        let mut acct = self.sim.fetch_account(now_ms).await?;
        if self.non_auth.load(Ordering::SeqCst) {
            acct.is_authoritative = false;
        }
        Ok(acct)
    }
    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        anyhow::ensure!(Instant::now() >= min_fresh_at);
        self.since_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(msg) = self.fail_since_msg.lock().unwrap().clone() {
            anyhow::bail!(msg);
        }
        self.fetch_account(now_ms).await
    }
}

type FaultSlot = (
    PairBasisCoordinator<FaultPort, FaultPort>,
    SimVenuePort,
    SimVenuePort,
    FaultPort,
);

fn mk_slot(id: &str, pv: VenueKind, pm: &str, hv: VenueKind, hm: &str) -> FaultSlot {
    let cfg = mk_pair_cfg(id, pv, pm, hv, hm);
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
    let p = FaultPort::new(p_sim.clone());
    let h = FaultPort::new(h_sim.clone());
    let coord =
        PairBasisCoordinator::new(cfg, p.clone(), h, 400.0, utc_day_from_ms(T0), None).unwrap();
    (coord, p_sim, h_sim, p)
}

async fn seed_and_warmup(
    coords: &mut [PairBasisCoordinator<FaultPort, FaultPort>],
    tele: &mut telemetry::PortfolioTelemetry,
    sims: &[&SimVenuePort],
) {
    for c in coords.iter_mut() {
        let (pa, ha) = c.reconcile_from_venues(T0).await.unwrap();
        tele.record_venue_account(c.config().primary.venue.as_str(), &pa);
        tele.record_venue_account(c.config().hedge.venue.as_str(), &ha);
    }
    for s in sims {
        s.set_book(l1_book(T0 + 1, 10_000, 10_002));
    }
    let mut fx = |_: &str, _: &str, t: u64| Some(FxQuote::new(1.0, 1.0, t));
    for c in coords.iter_mut() {
        let _ = c
            .step_live(&VirtualClock::new(T0 + 1), &mut fx, |_| Some("warmup"))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn r95a_codex_cooldown_matrix_blocks_dedup_skipped_slot_after_cooldown_and_recovers() {
    for (fail, offset) in [(false, 101_u64), (true, 101), (true, 2_101), (false, 2_101)] {
        let (a, ap, ah, ap_port) = mk_slot(
            "A",
            VenueKind::TradeXyz,
            "xyz:A",
            VenueKind::Entropy,
            "io:A",
        );
        let (b, bp, bh, bp_port) = mk_slot(
            "B",
            VenueKind::TradeXyz,
            "xyz:B",
            VenueKind::Entropy,
            "io:B",
        );
        let qty = Decimal::new(2, 1);
        bp.set_position(qty);
        bh.set_position(-qty);
        let mut coords = vec![a, b];
        let mut tele = telemetry::PortfolioTelemetry::from_env("r95a-matrix", T0);
        seed_and_warmup(&mut coords, &mut tele, &[&ap, &ah, &bp, &bh]).await;
        bh.set_position(Decimal::ZERO);
        *ap_port.fail_msg.lock().unwrap() =
            fail.then(|| "trade_xyz primary HTTP 429 rate limit".to_owned());

        let mut sweep = reconcile::ReconcileSweepState::default();
        let after = sweep
            .advance(&mut coords, &mut tele, || T0 + 100, || false)
            .await;
        assert_eq!(after.first_err.is_some(), fail);

        let now = T0 + offset;
        ap.set_book(l1_book(now, 10_000, 10_002));
        ah.set_book(l1_book(now, 10_000, 10_002));
        bp.set_book(l1_book(now, 9_998, 10_000));
        bh.set_book(l1_book(now, 10_020, 10_022));
        let (pv, hv) = (
            coords[1].config().primary.venue.as_str(),
            coords[1].config().hedge.venue.as_str(),
        );
        let siblings = SiblingBudgetSnapshot::capture(&coords, 1, pv, hv);
        let (clip, active) = (coords[1].config().clip_usd, sweep.is_active());
        let blocked = |ts, slot| {
            if tele.venue_in_cooldown(pv, ts) || tele.venue_in_cooldown(hv, ts) {
                return Some("venue_cooldown");
            }
            if active {
                return Some("reconcile_sweep_in_progress");
            }
            if siblings.pending_position_confirmation {
                return Some("pending_position_confirmation");
            }
            if siblings.confirmed_unplanned_residual {
                return Some("sibling_unplanned_residual");
            }
            let (win, agg, op, oh) = siblings.with_slot(slot);
            portfolio_notional_entry_block_reason(
                win,
                ts,
                agg,
                clip,
                200.0,
                tele.venue_allows_entry(pv, op, clip, 1.0, 10.0),
                tele.venue_allows_entry(hv, oh, clip, 1.0, 10.0),
            )
        };
        let mut fx = |_: &str, _: &str, t: u64| Some(FxQuote::new(1.0, 1.0, t));
        let (p0, h0) = (bp.submitted_orders().len(), bh.submitted_orders().len());
        let out = coords[1]
            .step_live_with_valuation(&VirtualClock::new(now), &mut fx, blocked)
            .await
            .unwrap();

        if fail {
            assert!(coords[0].has_pending_position_confirmation());
            assert!(coords[1].has_pending_position_confirmation());
            assert!(siblings.pending_position_confirmation && siblings.valuation_window.is_none());
            assert_eq!(
                (
                    bp.account_queries(),
                    bp.submitted_orders().len() - p0,
                    bh.submitted_orders().len() - h0
                ),
                (1, 0, 0)
            );
            assert!(
                matches!(out, PairStepOutcome::Hold { ref reason } if reason == "pending_position_confirmation" || reason == "venue_cooldown"),
                "fail={fail} offset={offset} must hold fail-closed, got {out:?}"
            );
            if offset == 2_101 {
                assert!(!tele.venue_in_cooldown(pv, now));
                assert!(reconcile::has_ready_pending_reconcile(&coords, &tele, now));
                *ap_port.fail_msg.lock().unwrap() = None;
                let rec = sweep
                    .advance_pending(&mut coords, &mut tele, || now, || false)
                    .await;
                assert!(rec.urgent_imbalance && rec.pending_only && rec.queried_any);
                assert!(bp_port.since_calls.load(Ordering::SeqCst) >= 2);
                assert_eq!(coords[1].confirmed_unplanned_residual_since_ms(), Some(now));
                let reduced = coords[1]
                    .step_live_with_valuation(&VirtualClock::new(now + 1), &mut fx, |_, _| None)
                    .await
                    .unwrap();
                assert!(
                    matches!(reduced, PairStepOutcome::SingleLegReduced { filled, .. } if filled == qty)
                );
                assert_eq!(bp.position() + bh.position(), Decimal::ZERO);
            }
        } else if offset == 101 {
            assert!(
                matches!(out, PairStepOutcome::SingleLegReduced { filled, .. } if filled == qty)
            );
            assert_eq!(bp.position() + bh.position(), Decimal::ZERO);
        } else {
            assert!(matches!(out, PairStepOutcome::HaltedRisk { .. }));
        }
    }
}

#[tokio::test]
async fn r95a_independent_venue_exits_during_cooldown_and_pending_recovery_skips_healthy_slots() {
    let (a, ap, ah, ap_port) = mk_slot(
        "A",
        VenueKind::TradeXyz,
        "xyz:A",
        VenueKind::Entropy,
        "io:A",
    );
    let (b, bp, bh, _) = mk_slot(
        "B",
        VenueKind::TradeXyz,
        "xyz:B",
        VenueKind::Entropy,
        "io:B",
    );
    let (c, cp, ch, _) = mk_slot("C", VenueKind::Arcus, "C-USD", VenueKind::Bulk, "C-USD");
    let qty = Decimal::new(2, 1);
    cp.set_position(qty);
    ch.set_position(-qty);
    let mut coords = vec![a, b, c];
    let mut tele = telemetry::PortfolioTelemetry::from_env("r95a-indep", T0);
    seed_and_warmup(&mut coords, &mut tele, &[&ap, &ah, &bp, &bh, &cp, &ch]).await;

    *ap_port.fail_msg.lock().unwrap() = Some("trade_xyz primary HTTP 429 rate limit".to_owned());
    let mut sweep = reconcile::ReconcileSweepState::default();
    let s1 = sweep
        .advance(&mut coords, &mut tele, || T0 + 100, || false)
        .await;
    assert!(s1.completed && s1.rate_limited);
    assert!(coords[0].has_pending_position_confirmation());
    assert!(coords[1].has_pending_position_confirmation());
    assert!(!coords[2].has_pending_position_confirmation());
    // Healthy C has inventory, so the full sweep checks it again using the shared fence.
    assert_eq!((bp.account_queries(), cp.account_queries()), (1, 3));

    // During trade_xyz cooldown: independent Arcus/Bulk slot C MUST still exit, MUST NOT enter.
    let mid_ts = T0 + 500;
    assert!(!reconcile::has_ready_pending_reconcile(
        &coords, &tele, mid_ts
    ));
    let sib_c = SiblingBudgetSnapshot::capture(&coords, 2, "arcus", "bulk");
    assert!(sib_c.pending_position_confirmation && sib_c.valuation_window.is_none());
    let mut fx = |_: &str, _: &str, t: u64| Some(FxQuote::new(1.0, 1.0, t));
    cp.set_book(l1_book(mid_ts, 10_020, 10_022));
    ch.set_book(l1_book(mid_ts, 10_000, 10_002));
    let exit_out = coords[2]
        .step_live_with_valuation(&VirtualClock::new(mid_ts), &mut fx, |_, _| {
            Some("pending_position_confirmation")
        })
        .await
        .unwrap();
    assert!(matches!(
        exit_out,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(
        (cp.position(), ch.position()),
        (Decimal::ZERO, Decimal::ZERO)
    );

    let try_ts = T0 + 600;
    cp.set_book(l1_book(try_ts, 9_998, 10_000));
    ch.set_book(l1_book(try_ts, 10_020, 10_022));
    let hold_out = coords[2]
        .step_live_with_valuation(&VirtualClock::new(try_ts), &mut fx, |_, _| {
            Some("pending_position_confirmation")
        })
        .await
        .unwrap();
    assert!(
        matches!(hold_out, PairStepOutcome::Hold { ref reason } if reason == "pending_position_confirmation")
    );

    // Cooldown expires at T0 + 2101: advance_pending queries ONLY pending slots A & B (NOT C).
    let rec_ts = T0 + 2_101;
    assert!(reconcile::has_ready_pending_reconcile(
        &coords, &tele, rec_ts
    ));
    *ap_port.fail_msg.lock().unwrap() = None;
    let s2 = sweep
        .advance_pending(&mut coords, &mut tele, || rec_ts, || false)
        .await;
    assert!(s2.completed && s2.pending_only && s2.queried_any && s2.first_err.is_none());
    assert!(
        !coords
            .iter()
            .any(PairBasisCoordinator::has_pending_position_confirmation)
    );
    assert_eq!(cp.account_queries(), 3, "healthy Arcus/Bulk not re-queried");
    assert!(
        !SiblingBudgetSnapshot::capture(&coords, 2, "arcus", "bulk").pending_position_confirmation
    );
}

#[tokio::test]
async fn r95a_persistent_429_and_non_authoritative_read_stay_pending_and_halt_at_limit() {
    let (a, _, _, ap_port) = mk_slot(
        "A",
        VenueKind::TradeXyz,
        "xyz:A",
        VenueKind::Entropy,
        "io:A",
    );
    let (b, bp, _, _) = mk_slot(
        "B",
        VenueKind::TradeXyz,
        "xyz:B",
        VenueKind::Entropy,
        "io:B",
    );
    let mut coords = vec![a, b];
    let mut tele = telemetry::PortfolioTelemetry::from_env("r95a-persist", T0);
    for c in &mut coords {
        c.reconcile_from_venues(T0).await.unwrap();
    }

    // 1. Non-authoritative read marks pending & skips sibling until authoritative success.
    ap_port.non_auth.store(true, Ordering::SeqCst);
    let mut sweep = reconcile::ReconcileSweepState::default();
    let s_na = sweep
        .advance(&mut coords, &mut tele, || T0 + 100, || false)
        .await;
    assert!(s_na.completed && s_na.first_err.is_some() && bp.account_queries() == 1);
    assert!(
        coords[0].has_pending_position_confirmation()
            && coords[1].has_pending_position_confirmation()
    );
    ap_port.non_auth.store(false, Ordering::SeqCst);
    let s_ok = sweep
        .advance_pending(&mut coords, &mut tele, || T0 + 500, || false)
        .await;
    assert!(s_ok.completed && s_ok.first_err.is_none());
    assert!(
        !coords
            .iter()
            .any(PairBasisCoordinator::has_pending_position_confirmation)
    );

    // 2. Persistent 429 across cooldowns hits reconcile_halt at limit without spamming B.
    *ap_port.fail_msg.lock().unwrap() = Some("trade_xyz primary HTTP 429 rate limit".to_owned());
    let mut daily_loss = DailyLossGuard::open(None, 0.05, 400.0, utc_day_from_ms(T0)).unwrap();
    let (mut consec, mut extra_bo, mut now, mut halted) = (0_u32, 0_u64, T0 + 1_000, None);
    for attempt in 0..5 {
        let step = if attempt == 0 {
            sweep
                .advance(&mut coords, &mut tele, || now, || false)
                .await
        } else {
            assert!(reconcile::has_ready_pending_reconcile(&coords, &tele, now));
            sweep
                .advance_pending(&mut coords, &mut tele, || now, || false)
                .await
        };
        assert!(step.completed && step.rate_limited);
        match reconcile::handle_completed_reconcile_step(
            "r95a-persist",
            step,
            &coords,
            &mut tele,
            &mut daily_loss,
            &mut consec,
            &mut extra_bo,
            now,
            5,
        ) {
            Ok(_) => {
                now = now.saturating_add(extra_bo.max(2_000) + 1);
                extra_bo = 0;
            }
            Err(reason) => {
                halted = Some(reason);
                break;
            }
        }
    }
    assert!(
        halted
            .as_deref()
            .is_some_and(|r| r.starts_with("reconcile_halt:"))
    );
    assert_eq!(bp.account_queries(), 2);
}

#[tokio::test]
async fn r95a_preserves_confirmed_residual_200ms_fast_path_and_shutdown_pause() {
    let (a, ap, ah, ap_port) = mk_slot(
        "A",
        VenueKind::TradeXyz,
        "xyz:A",
        VenueKind::Entropy,
        "io:A",
    );
    let (b, bp, bh, _) = mk_slot(
        "B",
        VenueKind::TradeXyz,
        "xyz:B",
        VenueKind::Entropy,
        "io:B",
    );
    let qty = Decimal::new(2, 1);
    bp.set_position(qty);
    bh.set_position(-qty);
    let mut coords = vec![a, b];
    let mut tele = telemetry::PortfolioTelemetry::from_env("r95a-fast-path", T0);
    for c in &mut coords {
        c.reconcile_from_venues(T0).await.unwrap();
    }
    bh.set_position(Decimal::ZERO);
    coords[1].reconcile_from_venues(T0 + 50).await.unwrap();
    assert_eq!(
        coords[1].confirmed_unplanned_residual_since_ms(),
        Some(T0 + 50)
    );

    *ap_port.fail_msg.lock().unwrap() = Some("trade_xyz primary HTTP 429 rate limit".to_owned());
    let mut sweep = reconcile::ReconcileSweepState::default();
    let s1 = sweep
        .advance(&mut coords, &mut tele, || T0 + 100, || false)
        .await;
    assert!(s1.completed && s1.rate_limited && coords[1].has_pending_position_confirmation());
    assert_eq!(
        coords[1].confirmed_unplanned_residual_since_ms(),
        Some(T0 + 50)
    );
    let mut fx = |_: &str, _: &str, t: u64| Some(FxQuote::new(1.0, 1.0, t));
    assert_eq!(
        telemetry::prioritize_slot_indices(&coords, T0 + 101, &mut fx)[0],
        1
    );
    for port in [&ap, &ah, &bp, &bh] {
        port.set_book(l1_book(T0 + 101, 10_000, 10_002));
    }
    let reduced = coords[1]
        .step_live_with_valuation(&VirtualClock::new(T0 + 101), &mut fx, |_, _| {
            Some("pending_position_confirmation")
        })
        .await
        .unwrap();
    assert!(matches!(reduced, PairStepOutcome::SingleLegReduced { filled, .. } if filled == qty));
    assert_eq!(bp.position() + bh.position(), Decimal::ZERO);

    *ap_port.fail_msg.lock().unwrap() = None;
    let paused = sweep
        .advance_pending(&mut coords, &mut tele, || T0 + 2_200, || true)
        .await;
    assert!(!paused.completed && paused.pending_only && sweep.is_active());
    assert_eq!(sweep.next_slot_idx(), Some(0));
}

#[tokio::test]
async fn r95a_run_reconcile_if_due_recovers_pending_slot_well_inside_30s_interval() {
    let (a, _, _, ap_port) = mk_slot(
        "A",
        VenueKind::TradeXyz,
        "xyz:A",
        VenueKind::Entropy,
        "io:A",
    );
    let (b, bp, bh, _) = mk_slot(
        "B",
        VenueKind::TradeXyz,
        "xyz:B",
        VenueKind::Entropy,
        "io:B",
    );
    let qty = Decimal::new(2, 1);
    bp.set_position(qty);
    bh.set_position(-qty);
    let mut coords = vec![a, b];
    let mut tele = telemetry::PortfolioTelemetry::from_env("r95a-30s", T0);
    for c in &mut coords {
        let (pa, ha) = c.reconcile_from_venues(T0).await.unwrap();
        tele.record_venue_account(c.config().primary.venue.as_str(), &pa);
        tele.record_venue_account(c.config().hedge.venue.as_str(), &ha);
    }
    bh.set_position(Decimal::ZERO);
    *ap_port.fail_msg.lock().unwrap() = Some("trade_xyz primary HTTP 429 rate limit".to_owned());

    let mut sweep = reconcile::ReconcileSweepState::default();
    let mut daily_loss = DailyLossGuard::open(None, 0.05, 400.0, utc_day_from_ms(T0)).unwrap();
    let mut retry_after = vec![0_u64; 2];
    let mut last_rec = Instant::now() - Duration::from_secs(31);
    let (mut consec, mut extra_bo) = (0_u32, 0_u64);

    let t1 = reconcile::run_reconcile_if_due(
        "r95a-30s",
        &mut sweep,
        &mut coords,
        &mut tele,
        &mut daily_loss,
        &mut retry_after,
        &mut last_rec,
        30_000,
        &mut consec,
        &mut extra_bo,
        5,
        || T0 + 100,
        || false,
    )
    .await
    .unwrap();
    assert!(!t1.urgent_imbalance && consec == 1 && bp.account_queries() == 1);
    assert!(
        coords[0].has_pending_position_confirmation()
            && coords[1].has_pending_position_confirmation()
    );

    let _ = reconcile::run_reconcile_if_due(
        "r95a-30s",
        &mut sweep,
        &mut coords,
        &mut tele,
        &mut daily_loss,
        &mut retry_after,
        &mut last_rec,
        30_000,
        &mut consec,
        &mut extra_bo,
        5,
        || T0 + 500,
        || false,
    )
    .await
    .unwrap();
    assert_eq!(bp.account_queries(), 1);

    *ap_port.fail_msg.lock().unwrap() = None;
    let t3 = reconcile::run_reconcile_if_due(
        "r95a-30s",
        &mut sweep,
        &mut coords,
        &mut tele,
        &mut daily_loss,
        &mut retry_after,
        &mut last_rec,
        30_000,
        &mut consec,
        &mut extra_bo,
        5,
        || T0 + 2_101,
        || false,
    )
    .await
    .unwrap();
    assert!(t3.urgent_imbalance);
    assert_eq!(
        coords[1].confirmed_unplanned_residual_since_ms(),
        Some(T0 + 2_101)
    );
    assert!(bp.account_queries() >= 3);
}

#[tokio::test]
async fn simultaneous_account_failures_preserve_each_leg_and_dedup_shared_429() {
    for phase in [
        "account query",
        "pending account confirmation",
        "imbalance confirmation",
    ] {
        for (pc, hc) in [(500, 429), (429, 500), (401, 429), (500, 0), (0, 429)] {
            let hard = pc == 401;
            let (mut a, ap, _, p) = if hard {
                mk_slot("A", VenueKind::Arcus, "A-USD", VenueKind::Entropy, "io:A")
            } else {
                mk_slot(
                    "A",
                    VenueKind::TradeXyz,
                    "xyz:A",
                    VenueKind::Entropy,
                    "io:A",
                )
            };
            let (b, bp, bh, _) =
                mk_slot("B", VenueKind::Hyperliquid, "B", VenueKind::Entropy, "io:B");
            let pv = a.config().primary.venue.as_str();
            if phase == "pending account confirmation" {
                a.mark_reconcile_unverified();
            } else if phase == "imbalance confirmation" {
                ap.set_position(Decimal::ONE);
            }
            for (port, code) in [(&p, pc), (a.hedge_port(), hc)] {
                if code > 0 {
                    let target = if phase == "imbalance confirmation" {
                        &port.fail_since_msg
                    } else {
                        &port.fail_msg
                    };
                    *target.lock().unwrap() = Some(format!("HTTP {code} synthetic_private_marker"));
                }
            }
            let mut coords = vec![a, b];
            let mut tele = telemetry::PortfolioTelemetry::from_env("dual_error", T0);
            let mut sweep = reconcile::ReconcileSweepState::default();
            let step = sweep.advance(&mut coords, &mut tele, || T0, || false).await;
            let msg = step.first_err.unwrap();
            assert!(
                msg.contains(phase) && !msg.contains("synthetic_private_marker"),
                "{msg}"
            );
            assert_eq!(step.rate_limited, pc == 429 || hc == 429);
            assert_eq!(step.transient_outage, !hard);
            assert!(step.completed && !step.urgent_imbalance);
            assert!(coords[0].has_pending_position_confirmation());
            assert_eq!(coords[1].has_pending_position_confirmation(), hc != 0);
            for (v, leg, code) in [(pv, "primary", pc), ("entropy", "hedge", hc)] {
                assert_eq!(msg.contains(leg), code > 0);
                if code > 0 {
                    assert!(msg.contains(&format!("{leg} account verification")));
                    assert!(msg.contains(&format!("HTTP {code}")));
                    assert_eq!(
                        step.failed_domains[reconcile::outage_domain(v)],
                        code == 401
                    );
                }
                assert_eq!(tele.venue_in_cooldown(v, T0 + 1), code > 0);
                assert_eq!(tele.venue_in_cooldown(v, T0 + 1999), code >= 429);
                assert!(!tele.venue_in_cooldown(v, T0 + 2000));
            }
            assert!(!tele.venue_in_cooldown("hyperliquid", T0 + 1));
            let reads = usize::from(hc == 0);
            assert_eq!((bp.account_queries(), bh.account_queries()), (reads, reads));
            let next = sweep
                .advance(&mut coords, &mut tele, || T0 + 75, || false)
                .await;
            assert!(next.completed && next.first_err.is_none());
            assert_eq!(
                (bp.account_queries(), bh.account_queries()),
                (2 * reads, 2 * reads)
            );
        }
    }
}

#[tokio::test]
async fn portfolio_daily_loss_brake_scales_slot_entry_clip_notional() {
    let (mut unbraked, up, uh, _) = mk_slot(
        "A",
        VenueKind::TradeXyz,
        "xyz:A",
        VenueKind::Entropy,
        "io:A",
    );
    let (mut braked, bp, bh, _) = mk_slot(
        "B",
        VenueKind::TradeXyz,
        "xyz:B",
        VenueKind::Entropy,
        "io:B",
    );
    for c in [&mut unbraked, &mut braked] {
        c.reconcile_from_venues(T0).await.unwrap();
    }
    for (p, h) in [(&up, &uh), (&bp, &bh)] {
        // Primary cheap (100.00/100.01), hedge rich (100.50/100.51) -> entry triggers immediately.
        p.set_book(l1_book(T0 + 100, 10_000, 10_001));
        h.set_book(l1_book(T0 + 100, 10_050, 10_051));
    }
    let mut fx = |_: &str, _: &str, t: u64| Some(FxQuote::new(1.0, 1.0, t));
    let clk = VirtualClock::new(T0 + 100);

    let full_out = unbraked
        .step_live_with_valuation_and_daily_loss(&clk, &mut fx, None, |_, _| None)
        .await
        .unwrap();
    assert!(
        matches!(full_out, PairStepOutcome::PairedExecuted { .. }),
        "expected unbraked execution, got {full_out:?}"
    );
    let full_qty = unbraked.core().inv_primary().abs();
    assert!(full_qty > Decimal::ZERO);

    let mut daily_loss = DailyLossGuard::open(None, 0.05, 400.0, utc_day_from_ms(T0)).unwrap();
    // 35% of $20 daily loss budget drawn down -> brake_tier 1 (0.75x).
    daily_loss.check(393.0, utc_day_from_ms(T0 + 100)).unwrap();
    assert_eq!(daily_loss.brake_tier(), 1);
    assert!((daily_loss.risk_scale() - 0.75).abs() < 1e-9);

    let braked_out = braked
        .step_live_with_valuation_and_daily_loss(&clk, &mut fx, Some(&daily_loss), |_, _| None)
        .await
        .unwrap();
    assert!(
        matches!(braked_out, PairStepOutcome::PairedExecuted { .. }),
        "expected braked execution, got {braked_out:?}"
    );
    let braked_qty = braked.core().inv_primary().abs();
    assert!(
        braked_qty > Decimal::ZERO && braked_qty < full_qty,
        "daily_loss 0.75x brake must shrink entry clip: full={full_qty}, braked={braked_qty}"
    );
}
