//! Adversarial red-team hardening regressions for `pair_basis` execution, slicing, SLA bounds,
//! dual-open residual step-downs, entry orphan-unwind pre-checks, and quantizer fail-closed safety.

use super::super::PairBasisCoordinator;
use super::slices::{
    MAX_CAP_COMPLIANT_SLICES, SlicePlanRequest, is_slice_venue_legal, leg_min_step_floors,
    leg_usd_prices, plan_cap_compliant_slices,
};
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenuePort,
};
use crate::strategy::basis_core::{NormalizedLegBook, session_regime_at};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig, PairStepOutcome};
use aleph_domain::VirtualClock;
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const T0: u64 = 1_797_300_000_000;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn mk_spec(
    venue: VenueKind,
    market: &str,
    step: &str,
    min_sz: &str,
    min_ntl: f64,
) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps: 0.30,
        taker_fee_bps: 0.90,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: d(step),
        min_order_size: d(min_sz),
        min_order_notional_usd: min_ntl,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_cfg(
    primary: VenueMarketSpec,
    hedge: VenueMarketSpec,
    first_leg: LegRole,
    max_order_usd: f64,
) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: "hardening_pair".to_owned(),
        primary,
        hedge,
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 200.0,
        max_order_usd,
        max_total_notional_usd: 200.0,
        max_hold_ms: 3_600_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: Some(first_leg),
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: false,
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
    NormalizedLegBook::from_l1(ts, ts, d(bid), d("50"), d(ask), d("50")).unwrap()
}

fn fx_one(_: &str, _: &str, ts: u64) -> Option<FxQuote> {
    Some(FxQuote::new(1.0, 1.0, ts))
}

#[derive(Clone)]
struct HangingRestPort {
    sim: SimVenuePort,
    hang_book: bool,
    book_calls: Arc<AtomicUsize>,
}

impl HangingRestPort {
    fn new(sim: SimVenuePort, hang_book: bool) -> Self {
        Self {
            sim,
            hang_book,
            book_calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl VenuePort for HangingRestPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.book_calls.fetch_add(1, Ordering::SeqCst);
        if self.hang_book {
            std::future::pending::<()>().await;
        }
        self.sim.fetch_book(now_ms).await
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

#[derive(Clone)]
struct BoundedTierQuantizerPort {
    sim: SimVenuePort,
    max_quantizable_px: Decimal,
}

#[async_trait]
impl VenuePort for BoundedTierQuantizerPort {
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
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    fn has_price_quantizer(&self) -> bool {
        true
    }
    fn quantize_limit_price(&self, price: Decimal, _is_buy: bool) -> Option<Decimal> {
        (price > Decimal::ZERO && price <= self.max_quantizable_px).then_some(price)
    }
}

#[tokio::test]
async fn adl_sla_bounds_hung_open_leg_and_dual_open_book_fetches_without_10s_stall() {
    // 1. Single-leg Primary, Single-leg Hedge, and Dual-open residual: hung fetch_book MUST time
    // out cleanly at `remaining_sla_ms + 1` and latch HaltedRisk instead of waiting 10s.
    for (p_pos, h_pos, hang_p, hang_h) in [
        (d("0.50"), Decimal::ZERO, true, false),
        (Decimal::ZERO, d("-0.50"), false, true),
        (d("0.30"), d("-0.15"), false, true),
    ] {
        let p_spec = mk_spec(VenueKind::Arcus, "SLA-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:SLA", "0.01", "0.01", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_position(p_pos);
        h_sim.set_position(h_pos);
        p_sim.set_book(mk_book(T0 + 380, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 380, "100.00", "100.02"));
        let p_port = HangingRestPort::new(p_sim.clone(), hang_p);
        let h_port = HangingRestPort::new(h_sim.clone(), hang_h);
        let mut c =
            PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None)
                .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        let started = Instant::now();
        // Start at +180ms -> only 20ms of 200ms SLA remain -> must halt in ~21ms.
        let out = tokio::time::timeout(
            Duration::from_millis(200),
            c.step_live(&VirtualClock::new(T0 + 380), fx_one, |_| None),
        )
        .await
        .expect("hung book during confirmed residual must be SLA-bounded")
        .unwrap();
        assert!(
            matches!(out, PairStepOutcome::HaltedRisk { ref reason } if reason.contains("sla_breached")),
            "expected sla_breached halt for ({p_pos},{h_pos}), got {out:?} in {:?}",
            started.elapsed()
        );
        assert!(c.is_halted());
        assert!(p_sim.submitted_orders().is_empty() && h_sim.submitted_orders().is_empty());
    }

    // 2. Already-breached dual-open residual (+250ms) halts IMMEDIATELY before awaiting either leg.
    let p_spec = mk_spec(VenueKind::Arcus, "DUAL-USD", "0.01", "0.01", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:DUAL", "0.01", "0.01", 10.0);
    let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
    let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
    p_sim.set_position(d("0.30"));
    h_sim.set_position(d("-0.15"));
    let p_port = HangingRestPort::new(p_sim, true);
    let h_port = HangingRestPort::new(h_sim, true);
    let p_calls = p_port.book_calls.clone();
    let h_calls = h_port.book_calls.clone();
    let mut c =
        PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None).unwrap();
    c.reconcile_from_venues(T0 + 200).await.unwrap();
    let out = tokio::time::timeout(
        Duration::from_millis(50),
        c.step_live(&VirtualClock::new(T0 + 450), fx_one, |_| None),
    )
    .await
    .expect("breached dual-open SLA must halt without awaiting books")
    .unwrap();
    assert!(matches!(out, PairStepOutcome::HaltedRisk { .. }) && c.is_halted());
    assert_eq!(p_calls.load(Ordering::SeqCst), 0);
    assert_eq!(h_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn primary_single_leg_rescue_never_polls_or_aborts_rest_only_flat_hedge() {
    let p_spec = mk_spec(VenueKind::Arcus, "NREST-USD", "0.01", "0.01", 5.0);
    let h_spec = mk_spec(VenueKind::Bulk, "NREST-USD", "0.01", "0.01", 10.0);
    let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
    let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
    p_sim.set_position(d("0.10"));
    p_sim.set_book(mk_book(T0 + 250, "100.00", "100.02"));
    let p_port = HangingRestPort::new(p_sim.clone(), false);
    let h_port = HangingRestPort::new(h_sim, true);
    let h_calls = h_port.book_calls.clone();
    let mut c =
        PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None).unwrap();
    c.reconcile_from_venues(T0 + 200).await.unwrap();
    let out = c
        .step_live(&VirtualClock::new(T0 + 250), fx_one, |_| None)
        .await
        .unwrap();
    assert!(matches!(out, PairStepOutcome::SingleLegReduced { filled, .. } if filled == d("0.10")));
    assert!(p_sim.position().is_zero());
    assert_eq!(
        h_calls.load(Ordering::SeqCst),
        0,
        "REST-only flat hedge must receive ZERO fetch_book polls during Primary rescue"
    );
}

#[tokio::test]
async fn dual_open_residual_step_down_respects_net_delta_min_notional_and_one_shot_recovery() {
    // 1A. Dual-open +0.10 / -0.30 (net -0.20), min_notional=$10, max_order_usd=$15, ask=100:
    // MUST step down to [0.10, 0.10] instead of [0.14] stranding $6 < $10 into 200ms ADL halt.
    {
        let p_spec = mk_spec(VenueKind::Arcus, "DU1A-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:DU1A", "0.01", "0.01", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 15.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_position(d("0.10"));
        h_sim.set_position(d("-0.30"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(mk_book(T0 + 240, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 240, "99.98", "100.00"));
        let r1 = c
            .step_live(&VirtualClock::new(T0 + 240), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(r1, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.10"))
        );
        p_sim.set_book(mk_book(T0 + 260, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 260, "99.98", "100.00"));
        let r2 = c
            .step_live(&VirtualClock::new(T0 + 260), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(r2, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.10"))
        );
        assert_eq!(p_sim.position() + h_sim.position(), Decimal::ZERO);
        assert!(!c.is_halted());
    }

    // 1B. Dual-open +0.60 / -0.15 (net +0.45), min_order_size=0.20, max_order_usd=$42:
    // MUST step down against eff_abs_delta to [0.25, 0.20] instead of 0.40 stranding 0.05 < 0.20.
    {
        let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:DU1B", "0.01", "0.20", 10.0);
        let h_spec = mk_spec(VenueKind::Entropy, "io:DU1B", "0.01", "0.01", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 42.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_position(d("0.60"));
        h_sim.set_position(d("-0.15"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(mk_book(T0 + 240, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 240, "100.00", "100.02"));
        let r1 = c
            .step_live(&VirtualClock::new(T0 + 240), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(r1, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d("0.25"))
        );
        p_sim.set_book(mk_book(T0 + 260, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 260, "100.00", "100.02"));
        let r2 = c
            .step_live(&VirtualClock::new(T0 + 260), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(r2, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d("0.20"))
        );
        assert_eq!(p_sim.position() + h_sim.position(), Decimal::ZERO);
        assert!(!c.is_halted());
    }

    // 1C. Unclipped 1-shot dual-open +0.20 / -1.20 (net -1.00), min_order_size=0.50, cap=$200:
    // MUST NOT shrink 1.00 down to 0.70; neutralizes to +0.20 / -0.20 in 1 order.
    {
        let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:DU1C", "0.1", "0.1", 10.0);
        let h_spec = mk_spec(VenueKind::Entropy, "io:DU1C", "0.1", "0.5", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 200.0);
        cfg.max_notional_usd = 500.0;
        cfg.max_total_notional_usd = 500.0;
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_position(d("0.20"));
        h_sim.set_position(d("-1.20"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(mk_book(T0 + 240, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 240, "99.98", "100.00"));
        let r1 = c
            .step_live(&VirtualClock::new(T0 + 240), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(r1, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("1.0"))
        );
        assert_eq!(p_sim.position(), d("0.20"));
        assert_eq!(h_sim.position(), d("-0.20"));
        assert!(!c.is_halted());
    }
}

#[tokio::test]
async fn quantize_failure_fails_closed_before_leg1_and_prevents_foreseeable_orphans() {
    let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:QF", "0.01", "0.01", 10.0);
    let h_spec = mk_spec(VenueKind::Arcus, "QF-USD", "0.01", "0.01", 5.0);
    let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
    let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
    // Hedge quantizer fails above 100.00 -> BUY limit 100.08 returns None -> MUST block Leg-1!
    let h_port = BoundedTierQuantizerPort {
        sim: h_sim.clone(),
        max_quantizable_px: d("100.00"),
    };
    let mut c = PairBasisCoordinator::new(
        cfg,
        p_sim.clone(),
        h_port,
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    // Short Primary, Buy Hedge entry (+20bp edge): Hedge BUY limit = 100.02 * 1.0008 = 100.10 > 100.
    p_sim.set_book(mk_book(T0 + 400, "100.25", "100.27"));
    h_sim.set_book(mk_book(T0 + 400, "100.00", "100.02"));
    let out = c
        .step_live(&VirtualClock::new(T0 + 400), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(
        out,
        PairStepOutcome::Hold {
            reason: "pair_order_unfeasible_under_venue_limits".to_owned()
        }
    );
    assert!(p_sim.submitted_orders().is_empty() && h_sim.submitted_orders().is_empty());
    assert!(!c.is_halted() && !c.core().in_flight());
}

#[tokio::test]
async fn entry_unwind_precheck_and_step_down_prevent_scale_in_halt_and_save_edge_bounded_entries() {
    // 1. Scale-in BUY (+0.20/-0.20, clip=10.05, min_ntl=10.0, bid=99.90, ask=100.00):
    // Unwind SELL 0.10 @ 99.90*(1-25bp) = 99.65 -> $9.965 < $10.00 (partial on +0.30) -> BLOCKED!
    {
        let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:SI", "0.01", "0.01", 10.0);
        let h_spec = mk_spec(VenueKind::Entropy, "io:SI", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 25.0);
        cfg.clip_usd = 10.05;
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_position(d("0.20"));
        h_sim.set_position(d("-0.20"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(mk_book(T0 + 400, "99.90", "100.00"));
        h_sim.set_book(mk_book(T0 + 400, "100.25", "100.30"));
        let out = c
            .step_live(&VirtualClock::new(T0 + 400), fx_one, |_| None)
            .await
            .unwrap();
        assert_eq!(
            out,
            PairStepOutcome::Hold {
                reason: "pair_order_unfeasible_under_venue_limits".to_owned()
            }
        );
        assert!(p_sim.submitted_orders().is_empty() && h_sim.submitted_orders().is_empty());
        assert!(!c.is_halted());
    }

    // 2. Entry SELL (0/0, min_sz=0.11, min_ntl=11.0, max_order_usd=20.0, bid=100.00, ask=100.02):
    // Raw 0.20 unwind BUY @ 100.27 = $20.054 > $20.00 -> steps entry down to 0.19 ($19.05 <= $20)
    // so if Leg-2 misses, unwind BUY 0.19 completes in 1 legal slice with ZERO stub & ZERO halt.
    {
        let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:ES", "0.01", "0.11", 11.0);
        let h_spec = mk_spec(VenueKind::Entropy, "io:ES", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 20.0);
        cfg.clip_usd = 20.0;
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        h_sim.push_outcome(SimOrderOutcome::Reject("leg2_missed".to_owned()));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        p_sim.set_book(mk_book(T0 + 400, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 400, "99.70", "99.72"));
        let out = c
            .step_live(&VirtualClock::new(T0 + 400), fx_one, |_| None)
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "enter", first_filled, orphan_unwound, residual, .. }
                if first_filled == d("0.19") && orphan_unwound == d("0.19") && residual.is_zero()
        ));
        assert!(p_sim.position().is_zero() && h_sim.position().is_zero());
        assert!(!c.is_halted());
    }

    // 3. Edge-bounded entry (`leg1_edge_bounded_min_net_bps = Some(2.0)`) on a +27 bp spike with
    // `clip_usd = max_order_usd = 20.0` steps down from 0.20 -> 0.19 instead of dropping entry.
    {
        let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:EB", "0.01", "0.01", 10.0);
        let h_spec = mk_spec(VenueKind::Entropy, "io:EB", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 20.0);
        cfg.clip_usd = 20.0;
        cfg.leg1_edge_bounded_min_net_bps = Some(2.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        p_sim.set_book(mk_book(T0 + 400, "99.88", "99.90"));
        h_sim.set_book(mk_book(T0 + 400, "100.17", "100.19"));
        let out = c
            .step_live(&VirtualClock::new(T0 + 400), fx_one, |_| None)
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "enter", first_filled, second_filled, residual, .. }
                if first_filled == d("0.19") && second_filled == d("0.19") && residual.is_zero()
        ));
    }
}

#[test]
fn slice_algebra_handles_exact_f64_thresholds_overflow_tiny_steps_and_over_16_prefix_reserve() {
    // 1. Exact binary64 edge thresholds: 10.3_f64 and 19.99_f64 must NOT suffer ulp drift.
    let req_10_3 = SlicePlanRequest {
        total_qty: d("0.10"),
        leg_pos: d("0.20"),
        is_buy: false,
        reduce_only: true,
        full_close_min_size_exempt: false,
        cap_px_usd: d("103.00"),
        min_notional_px_usd: d("103.00"),
        step_size: d("0.01"),
        min_order_size: d("0.01"),
        min_order_notional_usd: 10.3,
        max_order_usd: 19.99,
    };
    assert!(is_slice_venue_legal(d("0.10"), d("0.20"), &req_10_3));
    assert_eq!(
        plan_cap_compliant_slices(req_10_3).unwrap().slices,
        vec![d("0.10")]
    );
    let req_19_99 = SlicePlanRequest {
        cap_px_usd: d("199.90"),
        min_notional_px_usd: d("199.90"),
        ..req_10_3
    };
    assert!(is_slice_venue_legal(d("0.10"), d("0.20"), &req_19_99));
    assert_eq!(
        plan_cap_compliant_slices(req_19_99).unwrap().slices,
        vec![d("0.10")]
    );

    // 2. Checked multiplication in `leg_usd_prices`: never panics on Decimal::MAX * scale.
    assert_eq!(
        leg_usd_prices(LegRole::Primary, Decimal::MAX, d("2")),
        (Decimal::ZERO, Decimal::ZERO)
    );

    // 3. Extreme tiny values terminate in O(1) without infinite loop.
    let res = leg_min_step_floors(
        d("0.000000000000015"),
        d("0.000000000000015"),
        1.0,
        d("0.00000000000001"),
    );
    assert!(res.is_err());

    // 4. >16-slice incomplete prefix reserves `min_final_steps` instead of stranding 0.05 < 0.20.
    let req_big = SlicePlanRequest {
        total_qty: d("8.05"),
        leg_pos: d("8.05"),
        is_buy: false,
        reduce_only: true,
        full_close_min_size_exempt: false,
        cap_px_usd: d("100.00"),
        min_notional_px_usd: d("100.00"),
        step_size: d("0.01"),
        min_order_size: d("0.20"),
        min_order_notional_usd: 10.0,
        max_order_usd: 50.0,
    };
    let plan = plan_cap_compliant_slices(req_big).unwrap();
    assert!(!plan.complete);
    assert_eq!(plan.slices.len(), MAX_CAP_COMPLIANT_SLICES);
    let sum: Decimal = plan.slices.iter().copied().sum();
    assert_eq!(sum, d("7.85"));
    assert_eq!(req_big.total_qty - sum, d("0.20"));
}

#[tokio::test]
async fn unwind_dust_remainder_does_not_false_halt_coordinator() {
    let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:DUST", "0.01", "0.01", 10.0);
    let h_spec = mk_spec(VenueKind::Entropy, "io:DUST", "0.01", "0.01", 10.0);
    let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
    let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
    // Leg-1 fills 0.20, Leg-2 misses, Unwind fills 0.196 (leaving 0.004 <= dust_qty=0.005).
    p_sim.push_outcome(SimOrderOutcome::FillFull);
    h_sim.push_outcome(SimOrderOutcome::Reject("missed".to_owned()));
    p_sim.push_outcome(SimOrderOutcome::FillRatio(d("0.98")));
    let mut c = PairBasisCoordinator::new(
        cfg,
        p_sim.clone(),
        h_sim.clone(),
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    p_sim.set_book(mk_book(T0 + 400, "99.98", "100.00"));
    h_sim.set_book(mk_book(T0 + 400, "100.25", "100.27"));
    let out = c
        .step_live(&VirtualClock::new(T0 + 400), fx_one, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(out, PairStepOutcome::PairedExecuted { residual, .. } if residual <= d("0.005")),
        "dust unwind remainder must not false-halt: {out:?}"
    );
    assert!(!c.is_halted());
}

#[tokio::test]
async fn passive_exit_disable_during_us_rth_routes_ioc_without_inflating_bypass_counter() {
    // 2026-12-18T16:00:00Z (Fri 11:00 EST -> UsRth) and 2026-12-19T04:00:00Z (Fri 23:00 EST -> OffHours).
    let us_rth_ms: u64 = 1_797_609_600_000;
    let off_hours_ms: u64 = 1_797_652_800_000;
    assert_eq!(session_regime_at(us_rth_ms), SessionRegime::UsRth);
    assert_eq!(session_regime_at(off_hours_ms), SessionRegime::OffHours);

    let run_exit = |exit_ts: u64,
                    p_exit: (&'static str, &'static str),
                    h_exit: (&'static str, &'static str)| async move {
        let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:RTH", "0.01", "0.01", 10.0);
        let h_spec = mk_spec(VenueKind::Entropy, "io:RTH", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Hedge, 50.0);
        cfg.post_trade_refresh_lock = false;
        cfg.passive_exit_wait_ms = 500;
        cfg.passive_exit_improve_inside_spread = true;
        cfg.passive_exit_ioc_bypass_edge_bp = Some(2.5);
        cfg.passive_exit_disable_during_us_rth = true;
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(exit_ts),
            None,
        )
        .unwrap();

        // Enter symmetrically before the exit timestamp.
        let enter_ts = exit_ts - 2_000;
        p_sim.push_outcome(SimOrderOutcome::FillFull);
        h_sim.push_outcome(SimOrderOutcome::FillFull);
        p_sim.set_book(mk_book(enter_ts, "99.98", "100.00"));
        h_sim.set_book(mk_book(enter_ts, "100.25", "100.27"));
        let ent = c
            .step_live(&VirtualClock::new(enter_ts), fx_one, |_| None)
            .await
            .unwrap();
        assert!(matches!(ent, PairStepOutcome::PairedExecuted { .. }));

        // Execute exit at `exit_ts` with the supplied convergence books.
        p_sim.push_outcome(SimOrderOutcome::FillFull);
        h_sim.push_outcome(SimOrderOutcome::FillFull);
        p_sim.set_book(mk_book(exit_ts, p_exit.0, p_exit.1));
        h_sim.set_book(mk_book(exit_ts, h_exit.0, h_exit.1));
        let out = c
            .step_live(&VirtualClock::new(exit_ts), fx_one, |_| None)
            .await
            .unwrap();
        (out, c.metrics().clone())
    };

    // 1. US RTH marginal convergence (+0.5 bp < 2.5 bp): routes IOC with 0 bypass increments.
    let (rth_out, rth_m) = run_exit(us_rth_ms, ("100.005", "100.015"), ("99.99", "100.00")).await;
    assert!(
        matches!(
            rth_out,
            PairStepOutcome::PairedExecuted {
                first_leg_passive: false,
                ..
            }
        ),
        "US RTH exit must route IOC when passive_exit_disable_during_us_rth=true: {rth_out:?}"
    );
    assert_eq!(rth_m.executed_exits, 1);
    assert_eq!(rth_m.passive_exit_fills, 0);
    assert_eq!(
        rth_m.passive_exit_ioc_bypasses, 0,
        "US RTH IOC routing must not inflate passive_exit_ioc_bypasses"
    );

    // 2. OffHours same marginal convergence (+0.5 bp): passive ALO remains active.
    let (off_out, off_m) =
        run_exit(off_hours_ms, ("100.005", "100.015"), ("99.99", "100.00")).await;
    assert!(
        matches!(
            off_out,
            PairStepOutcome::PairedExecuted {
                first_leg_passive: true,
                ..
            }
        ),
        "OffHours marginal exit must remain passive ALO: {off_out:?}"
    );
    assert_eq!(off_m.executed_exits, 1);
    assert_eq!(off_m.passive_exit_fills, 1);
    assert_eq!(off_m.passive_exit_ioc_bypasses, 0);

    // 3. OffHours deep convergence (+3.5 bp >= 2.5 bp): bypasses into IOC and increments counter.
    let (deep_out, deep_m) =
        run_exit(off_hours_ms, ("100.035", "100.045"), ("99.99", "100.00")).await;
    assert!(
        matches!(
            deep_out,
            PairStepOutcome::PairedExecuted {
                first_leg_passive: false,
                ..
            }
        ),
        "OffHours deep convergence must bypass passive into IOC: {deep_out:?}"
    );
    assert_eq!(deep_m.executed_exits, 1);
    assert_eq!(deep_m.passive_exit_fills, 0);
    assert_eq!(deep_m.passive_exit_ioc_bypasses, 1);
}

#[path = "pair_basis_hardening_r3_tests.rs"]
mod carbon_r3;
