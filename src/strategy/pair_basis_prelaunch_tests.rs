//! Pre-launch red-team regression suite for pair-basis strategy execution:
//! - S2-P0-1: >1% ADL breach with venue-impossible partial trim forces unconditional IOC paired exit
//!   and halts after >200ms SLA if blocked by thin books.
//! - S2-P1-1: Valuation-unverified quote blocks still arm & enforce the 200ms ADL SLA for unpairable
//!   sub-1% stubs.
//! - S2-P1-2: Passive Leg-1 supervision propagates monotonic `passive_end_ms` high-water mark into
//!   post-Leg-1 hedge execution and journal records without timestamp inversion.
//! - S2-P2-1: Single-leg rescue book-fetch errors enforce monotonic elapsed floor under NTP step-back.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenuePort,
};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreEngine, BasisLegConstraints, BasisMarketContext,
    NormalizedLegBook, ResidualRecoveryPolicy,
};
use crate::strategy::kalman_basis::SessionRegime;
use aleph_domain::{Clock, JournalNs, MonotonicNs, VirtualClock};
use aleph_exec::journal::ExecutionJournal;
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde_json::Value;
use std::str::FromStr;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

const T0: u64 = 1_797_300_000_000;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn mk_spec(venue: VenueKind, market: &str, min_ntl: f64) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "growth_mode".to_owned(),
        settlement_currency: Some("USDC".to_owned()),
        maker_fee_bps: 0.30,
        taker_fee_bps: 0.90,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: d("0.01"),
        min_order_size: d("0.01"),
        min_order_notional_usd: min_ntl,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_book(ts: u64, bid: &str, ask: &str, sz: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(ts, ts, d(bid), d(sz), d(ask), d(sz)).unwrap()
}

fn mk_pair_cfg(primary: VenueMarketSpec, hedge: VenueMarketSpec) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: "prelaunch_hardening".to_owned(),
        primary,
        hedge,
        entry_bp: 8.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: true,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 50.0,
        max_total_notional_usd: 100.0,
        max_hold_ms: 43_200_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: Some(LegRole::Primary),
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: false,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: Some(1.0),
        passive_exit_wait_ms: 3_500,
        passive_exit_improve_inside_spread: true,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: Some(-2.0),
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    }
}

#[tokio::test]
async fn s2_p0_1_gt_1pct_sub_min_stub_forces_ioc_exit_on_non_convergent_book_and_halts_on_thin() {
    let p_spec = mk_spec(VenueKind::Arcus, "S2P0-USD", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:S2P0", 10.0);
    let cfg = mk_pair_cfg(p_spec.clone(), h_spec.clone());
    let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
    // (-0.11, +0.20) at $100 = 45% naked delta with $9 < $10 partial trim impossible.
    p_sim.set_position(d("-0.11"));
    h_sim.set_position(d("0.20"));
    let mut c = PairBasisCoordinator::new(
        cfg.clone(),
        p_sim.clone(),
        h_sim.clone(),
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c.reconcile_from_venues(T0 + 100).await.unwrap();

    // Non-convergent book (-25 bp < exit_bp=0 AND < timeout_exit_min_edge_bp=-2.0) with passive_exit_wait_ms=3500:
    // MUST immediately emit IOC paired exit 0.11, then close surviving +0.09 to (0, 0).
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    p_sim.set_book(mk_book(T0 + 200, "100.20", "100.25", "50"));
    h_sim.set_book(mk_book(T0 + 200, "100.00", "100.05", "50"));
    let out1 = c
        .step_live(&VirtualClock::new(T0 + 200), fx, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(
            out1,
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                first_leg_passive: false,
                first_filled,
                second_filled,
                ..
            } if first_filled == d("0.11") && second_filled == d("0.11")
        ),
        "expected immediate IOC paired exit 0.11, got {out1:?}"
    );
    assert_eq!((p_sim.position(), h_sim.position()), (d("0"), d("0.09")));

    p_sim.set_book(mk_book(T0 + 220, "100.20", "100.25", "50"));
    h_sim.set_book(mk_book(T0 + 220, "100.00", "100.05", "50"));
    let out2 = c
        .step_live(&VirtualClock::new(T0 + 220), fx, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(out2, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.09")),
        "expected immediate Hedge close 0.09, got {out2:?}"
    );
    assert!(p_sim.position().is_zero() && h_sim.position().is_zero() && !c.is_halted());

    // Persistent thin book blocking forced paired exit MUST halt after >200ms SLA.
    p_sim.set_position(d("-0.11"));
    h_sim.set_position(d("0.20"));
    let mut thin = PairBasisCoordinator::new(
        cfg,
        p_sim.clone(),
        h_sim.clone(),
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    thin.reconcile_from_venues(T0 + 500).await.unwrap();
    p_sim.set_book(mk_book(T0 + 600, "100.20", "100.25", "0.001"));
    h_sim.set_book(mk_book(T0 + 600, "100.00", "100.05", "0.001"));
    assert!(matches!(
        thin.step_live(&VirtualClock::new(T0 + 600), fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::Hold { .. }
    ));
    p_sim.set_book(mk_book(T0 + 801, "100.20", "100.25", "0.001"));
    h_sim.set_book(mk_book(T0 + 801, "100.00", "100.05", "0.001"));
    assert!(matches!(
        thin.step_live(&VirtualClock::new(T0 + 801), fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::HaltedRisk { .. }
    ));
}

#[test]
fn s2_p1_1_sub_1pct_unpairable_stub_arms_and_halts_under_valuation_unverified_block() {
    let mut cfg = mk_pair_cfg(
        mk_spec(VenueKind::Arcus, "S2P1-USD", 5.0),
        mk_spec(VenueKind::TradeXyz, "xyz:S2P1", 10.0),
    )
    .to_basis_core_config();
    cfg.residual_policy = ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg;
    cfg.max_order_usd = 50.0;
    cfg.slippage_bps = 8.0;
    cfg.persist_ms = 0;
    let constraints = BasisLegConstraints {
        primary_step_size: d("0.01"),
        hedge_step_size: d("0.01"),
        primary_min_order_size: d("0.01"),
        hedge_min_order_size: d("0.01"),
        primary_min_order_notional_usd: 5.0,
        hedge_min_order_notional_usd: 10.0,
        primary_full_close_min_size_exempt: false,
        hedge_full_close_min_size_exempt: false,
    };
    let mut eng = BasisCoreEngine::new(cfg, constraints).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 500.0, 1_000).unwrap();
    eng.reconcile_positions(d("-1.00"), d("1.01"), 1_000, 1_000, 1_000);
    let ctx = BasisMarketContext {
        quote_block_reason: Some("hedge_valuation_unverified"),
        exit_refresh_quotes_ordered: true,
        ..Default::default()
    };
    let p1 = mk_book(2_000, "8.98", "9.00", "0.10");
    let h1 = mk_book(2_000, "9.00", "9.02", "0.10");
    assert_eq!(
        eng.on_books_with_context(
            BasisCoreBooksInput {
                now_ms: 2_000,
                primary: &p1,
                hedge: &h1,
                daily_loss: &guard,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            },
            ctx,
        ),
        BasisCoreAction::Hold {
            reason: "residual_recovery_blocked"
        }
    );
    assert_eq!(eng.unplanned_residual_since_ms(), Some(2_000));
    let p2 = mk_book(2_201, "8.98", "9.00", "0.10");
    let h2 = mk_book(2_201, "9.00", "9.02", "0.10");
    assert!(matches!(
        eng.on_books_with_context(
            BasisCoreBooksInput {
                now_ms: 2_201,
                primary: &p2,
                hedge: &h2,
                daily_loss: &guard,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            },
            ctx,
        ),
        BasisCoreAction::HaltAndFlatten {
            elapsed_ms: 201,
            ..
        }
    ));
}

#[tokio::test(start_paused = true)]
async fn s2_p1_2_passive_wait_propagates_monotonic_clock_floor_into_leg2_journal() {
    let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:PASS", 10.0);
    let h_spec = mk_spec(VenueKind::Entropy, "io:PASS", 10.0);
    let mut cfg = mk_pair_cfg(p_spec.clone(), h_spec.clone());
    cfg.passive_exit_wait_ms = 200;
    cfg.passive_exit_cancel_edge_floor_bps = 0.0;
    let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
    p_sim.set_position(d("0.20"));
    h_sim.set_position(d("-0.20"));
    let dir = std::env::temp_dir().join(format!("aleph-s2-p1-2-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let jpath = dir.join("journal.jsonl");
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    journal
        .write_session_start(
            "pair_basis",
            "track02",
            "s2-p1-2",
            JournalNs(T0 * 1_000_000),
        )
        .unwrap();
    let mut c = PairBasisCoordinator::new(
        cfg,
        p_sim.clone(),
        h_sim.clone(),
        10_000.0,
        utc_day_from_ms(T0),
        Some(journal),
    )
    .unwrap();
    c.reconcile_from_venues(T0).await.unwrap();
    p_sim.set_book(mk_book(T0 + 50, "100.10", "100.20", "50"));
    h_sim.set_book(mk_book(T0 + 50, "100.00", "100.04", "50"));
    p_sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ONE,
    });
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    // Fixed VirtualClock while Tokio paused time advances 200ms inside passive wait:
    // Leg-2 & journal timestamps must stay monotonic (>= T0 + 200), never regressing to T0 + 50.
    let out = c
        .step_live(&VirtualClock::new(T0 + 50), fx, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(
            out,
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                first_leg_passive: true,
                first_filled,
                second_filled,
                ..
            } if first_filled == d("0.20") && second_filled == d("0.20")
        ),
        "expected passive exit filled on cancel, got {out:?}"
    );
    let raw = std::fs::read_to_string(&jpath).unwrap();
    let ts: Vec<u64> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["journal_ns"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert!(
        ts.len() >= 4 && ts.windows(2).all(|w| w[0] <= w[1]),
        "non-monotonic journal_ns: {ts:?}"
    );
    assert!(
        *ts.last().unwrap() >= (T0 + 200) * 1_000_000,
        "leg-2 journal must carry passive_end_ms floor: {ts:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn s2_p2_1_single_leg_rescue_book_error_uses_monotonic_floor_under_ntp_step_back() {
    #[derive(Clone)]
    struct StepBackClock {
        unix_ms: Arc<AtomicU64>,
        mono_ms: Arc<AtomicU64>,
    }
    impl Clock for StepBackClock {
        fn now_monotonic_ns(&self) -> MonotonicNs {
            MonotonicNs(self.mono_ms.load(Ordering::SeqCst) * 1_000_000)
        }
        fn now_unix_ns(&self) -> u64 {
            self.unix_ms.load(Ordering::SeqCst) * 1_000_000
        }
    }
    struct FailingHedgePort {
        sim: SimVenuePort,
        clock: StepBackClock,
    }
    #[async_trait]
    impl VenuePort for FailingHedgePort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, _now_ms: u64) -> Result<NormalizedLegBook> {
            // 120ms real monotonic elapsed, but NTP stepped wall clock back 60ms.
            self.clock.mono_ms.fetch_add(120, Ordering::SeqCst);
            self.clock.unix_ms.fetch_sub(60, Ordering::SeqCst);
            anyhow::bail!("synthetic hedge book error")
        }
        async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
            self.sim.fetch_account(now_ms).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }

    let p_spec = mk_spec(VenueKind::Arcus, "NTP-USD", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:NTP", 10.0);
    let cfg = mk_pair_cfg(p_spec.clone(), h_spec.clone());
    let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
    h_sim.set_position(d("0.20"));
    let clock = StepBackClock {
        unix_ms: Arc::new(AtomicU64::new(T0 + 100)),
        mono_ms: Arc::new(AtomicU64::new(100)),
    };
    let mut c = PairBasisCoordinator::new(
        cfg,
        p_sim,
        FailingHedgePort {
            sim: h_sim,
            clock: clock.clone(),
        },
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c.reconcile_from_venues(T0).await.unwrap();
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let out = c.step_live(&clock, fx, |_| None).await.unwrap();
    assert!(
        matches!(out, PairStepOutcome::HaltedRisk { .. }),
        "monotonic elapsed floor (220ms > 200ms) must trigger HaltedRisk even when NTP stepped unix_ms back: {out:?}"
    );
}

#[tokio::test]
async fn r9_p0_forced_exit_sla_survives_flicker_zero_fill_stale_book_and_partial_unfeasible() {
    let p_spec = mk_spec(VenueKind::Arcus, "R9SLA-USD", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:R9SLA", 10.0);
    let cfg = mk_pair_cfg(p_spec.clone(), h_spec.clone());
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));

    // (A) Thin book arms forced_paired_exit_blocked_since_ms; 0-fill depth flicker does NOT wipe
    // it; subsequent stale book after >200ms halts immediately.
    let p_sim = SimVenuePort::new(p_spec.clone(), 5_000.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec.clone(), 5_000.0).unwrap();
    p_sim.set_position(d("-0.11"));
    h_sim.set_position(d("0.20"));
    let mut c = PairBasisCoordinator::new(
        cfg.clone(),
        p_sim.clone(),
        h_sim.clone(),
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c.reconcile_from_venues(T0 + 500).await.unwrap();
    p_sim.set_book(mk_book(T0 + 600, "100.20", "100.25", "0.001"));
    h_sim.set_book(mk_book(T0 + 600, "100.00", "100.05", "0.001"));
    assert!(matches!(
        c.step_live(&VirtualClock::new(T0 + 600), fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::Hold { .. }
    ));
    assert_eq!(c.confirmed_unplanned_residual_since_ms(), Some(T0 + 600));

    // Depth flickers to 0.20 at T0 + 750, but Leg-1 IOC misses (0 fill): timer MUST stay T0 + 600!
    p_sim.push_outcome(SimOrderOutcome::Reject("sniped".into()));
    p_sim.set_book(mk_book(T0 + 750, "100.20", "100.25", "0.20"));
    h_sim.set_book(mk_book(T0 + 750, "100.00", "100.05", "0.20"));
    assert!(matches!(
        c.step_live(&VirtualClock::new(T0 + 750), fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::Hold { .. }
    ));
    assert_eq!(c.confirmed_unplanned_residual_since_ms(), Some(T0 + 600));

    // At T0 + 801 (> 200ms SLA), even a stale book triggers immediate HaltedRisk.
    p_sim.set_book(mk_book(T0, "100.20", "100.25", "50"));
    h_sim.set_book(mk_book(T0, "100.00", "100.05", "50"));
    assert!(matches!(
        c.step_live(&VirtualClock::new(T0 + 801), fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::HaltedRisk { .. }
    ));

    // (B) Coordinator partial-depth unfeasible on (-0.30, +0.39) @ $95 (23% naked delta, p_vis=0.11 < 0.30)
    // MUST arm forced_paired_exit_blocked_since_ms and halt past 200ms.
    p_sim.set_position(d("-0.30"));
    h_sim.set_position(d("0.39"));
    let mut c2 = PairBasisCoordinator::new(
        cfg.clone(),
        p_sim.clone(),
        h_sim.clone(),
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c2.reconcile_from_venues(T0 + 500).await.unwrap();
    p_sim.set_book(mk_book(T0 + 600, "99.80", "99.82", "0.10"));
    h_sim.set_book(mk_book(T0 + 600, "100.15", "100.17", "50"));
    assert!(matches!(
        c2.step_live(&VirtualClock::new(T0 + 600), fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::Hold { .. }
    ));
    assert_eq!(c2.confirmed_unplanned_residual_since_ms(), Some(T0 + 600));
    p_sim.set_book(mk_book(T0 + 801, "99.80", "99.82", "0.10"));
    h_sim.set_book(mk_book(T0 + 801, "100.15", "100.17", "50"));
    assert!(matches!(
        c2.step_live(&VirtualClock::new(T0 + 801), fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::HaltedRisk { .. }
    ));

    // (C) Ghost BBO after Clip 1 (refresh_ok == false) MUST NOT fire forced IOC exit into
    // already-consumed book; once books refresh, Clip 2 fires cleanly.
    let mut c3_cfg = cfg;
    c3_cfg.max_order_usd = 20.5;
    c3_cfg.passive_exit_wait_ms = 0;
    p_sim.set_position(d("-0.31"));
    h_sim.set_position(d("0.40"));
    let mut c3 = PairBasisCoordinator::new(
        c3_cfg,
        p_sim.clone(),
        h_sim.clone(),
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c3.reconcile_from_venues(T0 + 500).await.unwrap();
    p_sim.set_book(mk_book(T0 + 600, "100.20", "100.25", "50"));
    h_sim.set_book(mk_book(T0 + 600, "100.00", "100.05", "50"));
    assert!(matches!(
        c3.step_live(&VirtualClock::new(T0 + 600), fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::PairedExecuted { kind: "exit", first_filled, .. } if first_filled == d("0.20")
    ));
    assert_eq!(
        (p_sim.position(), h_sim.position()),
        (d("-0.11"), d("0.20"))
    );
    assert!(matches!(
        c3.step_live(&VirtualClock::new(T0 + 605), fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::Hold { ref reason } if reason == "forced_exit_awaiting_refresh"
    ));
    assert_eq!(
        (p_sim.position(), h_sim.position()),
        (d("-0.11"), d("0.20"))
    );
}

#[tokio::test]
async fn r9_p0_residual_step_skips_vwap_backfill_and_hedged_multislice_backfills_weighted_vwap() {
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone)]
    struct DeferredVwapPort {
        sim: SimVenuePort,
        backfill_calls: Arc<AtomicUsize>,
        backfill_px_first: Decimal,
        backfill_px_second: Decimal,
    }
    #[async_trait]
    impl VenuePort for DeferredVwapPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
            self.sim.fetch_book(now_ms).await
        }
        async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
            self.sim.fetch_account(now_ms).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }
        async fn submit_with_journal_urgent(
            &self,
            req: &VenueOrderReq,
            before_send: &mut crate::runtime::venue_port::BeforeSend<'_>,
        ) -> Result<VenueOrderResult> {
            let mut r = self.sim.submit_with_journal(req, before_send).await?;
            r.avg_fill_price = None;
            r.exchange_order_id = Some(format!("oid-{}", req.client_order_id));
            Ok(r)
        }
        async fn resolve_order_fill_vwap(
            &self,
            _order_id: &str,
            _filled_qty: Decimal,
        ) -> Option<Decimal> {
            let n = self.backfill_calls.fetch_add(1, Ordering::SeqCst);
            Some(if n == 0 {
                self.backfill_px_first
            } else {
                self.backfill_px_second
            })
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }

    let p_spec = mk_spec(VenueKind::Arcus, "BF-USD", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:BF", 10.0);
    let mut cfg = mk_pair_cfg(p_spec.clone(), h_spec.clone());
    cfg.passive_exit_wait_ms = 0;
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));

    // (1) Residual-leaving forced exit (-0.11, +0.20) -> (0, +0.09) MUST make 0 backfill calls.
    let p_sim = SimVenuePort::new(p_spec.clone(), 5_000.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec.clone(), 5_000.0).unwrap();
    let p_bf = Arc::new(AtomicUsize::new(0));
    let h_bf = Arc::new(AtomicUsize::new(0));
    p_sim.set_position(d("-0.11"));
    h_sim.set_position(d("0.20"));
    let mut c = PairBasisCoordinator::new(
        cfg.clone(),
        DeferredVwapPort {
            sim: p_sim.clone(),
            backfill_calls: Arc::clone(&p_bf),
            backfill_px_first: d("100.25"),
            backfill_px_second: d("100.25"),
        },
        DeferredVwapPort {
            sim: h_sim.clone(),
            backfill_calls: Arc::clone(&h_bf),
            backfill_px_first: d("100.00"),
            backfill_px_second: d("100.00"),
        },
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c.reconcile_from_venues(T0 + 100).await.unwrap();
    p_sim.set_book(mk_book(T0 + 200, "100.20", "100.25", "50"));
    h_sim.set_book(mk_book(T0 + 200, "100.00", "100.05", "50"));
    let out = c
        .step_live(&VirtualClock::new(T0 + 200), fx, |_| None)
        .await
        .unwrap();
    assert!(matches!(
        out,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(p_bf.load(Ordering::SeqCst), 0);
    assert_eq!(h_bf.load(Ordering::SeqCst), 0);

    // (2) Hedged 2-slice Leg-2 entry (clip=22, max_order_usd=13 -> 2 slices on Hedge) MUST
    // backfill BOTH Leg-1 and multi-slice weighted Leg-2 VWAP once post-step residual is 0.
    cfg.clip_usd = 24.0;
    cfg.max_order_usd = 13.0;
    cfg.max_notional_usd = 50.0;
    cfg.entry_bp = 8.0;
    p_sim.set_position(Decimal::ZERO);
    h_sim.set_position(Decimal::ZERO);
    let mut c2 = PairBasisCoordinator::new(
        cfg,
        DeferredVwapPort {
            sim: p_sim.clone(),
            backfill_calls: Arc::clone(&p_bf),
            backfill_px_first: d("100.00"),
            backfill_px_second: d("100.00"),
        },
        DeferredVwapPort {
            sim: h_sim.clone(),
            backfill_calls: Arc::clone(&h_bf),
            backfill_px_first: d("100.30"),
            backfill_px_second: d("100.50"),
        },
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c2.reconcile_from_venues(T0 + 300).await.unwrap();
    p_sim.set_book(mk_book(T0 + 400, "99.98", "100.00", "50"));
    h_sim.set_book(mk_book(T0 + 400, "100.30", "100.35", "50"));
    let out2 = c2
        .step_live(&VirtualClock::new(T0 + 400), fx, |_| None)
        .await
        .unwrap();
    match out2 {
        PairStepOutcome::PairedExecuted {
            first_avg_px,
            second_avg_px,
            ..
        } => {
            assert_eq!(first_avg_px, Some(d("100.00")));
            assert!(
                second_avg_px.is_some(),
                "multi-slice hedged Leg-2 must backfill weighted VWAP"
            );
            assert!(h_bf.load(Ordering::SeqCst) >= 1);
        }
        other => panic!("expected PairedExecuted, got {other:?}"),
    }
}

#[tokio::test]
async fn r9_p1_ntp_step_back_floors_rescue_single_leg_primary_and_dual_books() {
    #[derive(Clone)]
    struct StepBackClock {
        unix_ms: Arc<AtomicU64>,
        mono_ms: Arc<AtomicU64>,
    }
    impl Clock for StepBackClock {
        fn now_monotonic_ns(&self) -> MonotonicNs {
            MonotonicNs(self.mono_ms.load(Ordering::SeqCst) * 1_000_000)
        }
        fn now_unix_ns(&self) -> u64 {
            self.unix_ms.load(Ordering::SeqCst) * 1_000_000
        }
    }
    struct StepBackPrimaryPort {
        sim: SimVenuePort,
        clock: StepBackClock,
    }
    #[async_trait]
    impl VenuePort for StepBackPrimaryPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
            self.clock.mono_ms.fetch_add(120, Ordering::SeqCst);
            self.clock.unix_ms.fetch_sub(60, Ordering::SeqCst);
            Ok(mk_book(now_ms, "100.00", "100.02", "50"))
        }
        async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
            self.sim.fetch_account(now_ms).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }

    let p_spec = mk_spec(VenueKind::Arcus, "NTPP-USD", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:NTPP", 10.0);
    let cfg = mk_pair_cfg(p_spec.clone(), h_spec.clone());
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));

    // (1) Primary single-leg rescue under NTP step-back (elapsed 220ms > 200ms) -> HaltedRisk.
    let p_sim = SimVenuePort::new(p_spec.clone(), 5_000.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec.clone(), 5_000.0).unwrap();
    p_sim.set_position(d("0.20"));
    let clock = StepBackClock {
        unix_ms: Arc::new(AtomicU64::new(T0 + 100)),
        mono_ms: Arc::new(AtomicU64::new(100)),
    };
    let mut c = PairBasisCoordinator::new(
        cfg.clone(),
        StepBackPrimaryPort {
            sim: p_sim.clone(),
            clock: clock.clone(),
        },
        h_sim.clone(),
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c.reconcile_from_venues(T0).await.unwrap();
    let out = c.step_live(&clock, fx, |_| None).await.unwrap();
    assert!(
        matches!(out, PairStepOutcome::HaltedRisk { .. }),
        "rescue_single_leg_primary must enforce monotonic floor under NTP step-back: {out:?}"
    );

    // (2) Dual-open residual (BookFetchOutcome::Both) under NTP step-back -> HaltedRisk.
    p_sim.set_position(d("-0.10"));
    h_sim.set_position(d("0.25"));
    h_sim.set_book(mk_book(T0 + 100, "100.00", "100.02", "50"));
    let clock2 = StepBackClock {
        unix_ms: Arc::new(AtomicU64::new(T0 + 100)),
        mono_ms: Arc::new(AtomicU64::new(100)),
    };
    let mut c2 = PairBasisCoordinator::new(
        cfg,
        StepBackPrimaryPort {
            sim: p_sim,
            clock: clock2.clone(),
        },
        h_sim,
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c2.reconcile_from_venues(T0).await.unwrap();
    let out2 = c2.step_live(&clock2, fx, |_| None).await.unwrap();
    assert!(
        matches!(out2, PairStepOutcome::HaltedRisk { .. }),
        "BookFetchOutcome::Both must enforce monotonic floor under NTP step-back: {out2:?}"
    );
}
