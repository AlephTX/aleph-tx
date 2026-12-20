//! 38-slot production-readiness regression tests (sub-1% residual handling, sweep sleep yield,
//! post-429 shared-fence reconcile, coalesced shutdown verification, and boundary tail handoff).

use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig};
use aleph_domain::VirtualClock;
use anyhow::ensure;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const T0: u64 = 1_797_400_000_000;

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
    pair_id: &str,
    primary: VenueMarketSpec,
    hedge: VenueMarketSpec,
    max_order_usd: f64,
    max_notional_usd: f64,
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
        max_notional_usd,
        max_order_usd,
        max_total_notional_usd: max_notional_usd,
        max_hold_ms: 3_600_000,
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
    NormalizedLegBook::from_l1(ts, ts, d(bid), d("500"), d(ask), d("500")).unwrap()
}

fn fx_one(_: &str, _: &str, ts: u64) -> Option<FxQuote> {
    Some(FxQuote::new(1.0, 1.0, ts))
}

/// Process-wide mock matching `VerificationReads::read`: enforces monotonic fences
/// (`fence >= *current`, otherwise `"account verification round superseded"`) and counts distinct
/// venue network rounds for both `fetch_account_since` and `cancel_all_since`.
#[derive(Default)]
struct SharedVenueFenceBook {
    acct_fence: Mutex<BTreeMap<&'static str, Instant>>,
    acct_rounds: Mutex<BTreeMap<&'static str, usize>>,
    cancel_fence: Mutex<BTreeMap<&'static str, Instant>>,
    cancel_rounds: Mutex<BTreeMap<&'static str, usize>>,
    fail_next_429: Mutex<BTreeMap<&'static str, bool>>,
}

impl SharedVenueFenceBook {
    fn set_fail_429(&self, venue: &'static str, fail: bool) {
        self.fail_next_429.lock().unwrap().insert(venue, fail);
    }

    fn acct_round_count(&self, venue: &'static str) -> usize {
        *self.acct_rounds.lock().unwrap().get(venue).unwrap_or(&0)
    }

    fn total_acct_rounds(&self) -> usize {
        self.acct_rounds.lock().unwrap().values().sum()
    }

    fn total_cancel_rounds(&self) -> usize {
        self.cancel_rounds.lock().unwrap().values().sum()
    }

    fn record_fence(
        fences: &Mutex<BTreeMap<&'static str, Instant>>,
        rounds: &Mutex<BTreeMap<&'static str, usize>>,
        venue: &'static str,
        fence: Instant,
        label: &str,
    ) -> Result<()> {
        let mut g = fences.lock().unwrap();
        match g.get(&venue).copied() {
            Some(prev) => {
                ensure!(fence >= prev, "{label} verification round superseded");
                if fence > prev {
                    g.insert(venue, fence);
                    *rounds.lock().unwrap().entry(venue).or_insert(0) += 1;
                }
            }
            None => {
                g.insert(venue, fence);
                *rounds.lock().unwrap().entry(venue).or_insert(0) += 1;
            }
        }
        Ok(())
    }

    fn record_acct_fence(&self, venue: &'static str, fence: Instant) -> Result<()> {
        Self::record_fence(&self.acct_fence, &self.acct_rounds, venue, fence, "account")
    }

    fn record_cancel_fence(&self, venue: &'static str, fence: Instant) -> Result<()> {
        Self::record_fence(
            &self.cancel_fence,
            &self.cancel_rounds,
            venue,
            fence,
            "cancel",
        )
    }
}

#[derive(Clone)]
struct FenceCoalescingPort {
    sim: SimVenuePort,
    shared: Arc<SharedVenueFenceBook>,
    glitch_once_qty: Arc<Mutex<Option<Decimal>>>,
    uncached_account_calls: Arc<AtomicUsize>,
}

impl FenceCoalescingPort {
    fn new(sim: SimVenuePort, shared: Arc<SharedVenueFenceBook>) -> Self {
        Self {
            sim,
            shared,
            glitch_once_qty: Arc::new(Mutex::new(None)),
            uncached_account_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn inject_read1_glitch(&self, qty: Decimal) {
        *self.glitch_once_qty.lock().unwrap() = Some(qty);
    }
}

#[async_trait]
impl VenuePort for FenceCoalescingPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.sim.fetch_book(now_ms).await
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let venue = self.sim.spec().venue.as_str();
        if self
            .shared
            .fail_next_429
            .lock()
            .unwrap()
            .remove(venue)
            .unwrap_or(false)
        {
            anyhow::bail!("HTTP status client error (429 Too Many Requests) on {venue}");
        }
        self.uncached_account_calls.fetch_add(1, Ordering::SeqCst);
        let mut acct = self.sim.fetch_account(now_ms).await?;
        if let Some(glitch) = self.glitch_once_qty.lock().unwrap().take() {
            acct.position_qty = glitch;
        }
        Ok(acct)
    }

    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        let venue = self.sim.spec().venue.as_str();
        self.shared.record_acct_fence(venue, min_fresh_at)?;
        let mut acct = self.sim.fetch_account(now_ms).await?;
        if let Some(glitch) = self.glitch_once_qty.lock().unwrap().take() {
            acct.position_qty = glitch;
        }
        Ok(acct)
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.sim.submit_order(req).await
    }

    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }

    async fn cancel_all_since(&self, _now_ms: u64, min_fresh_at: Instant) -> Result<usize> {
        let venue = self.sim.spec().venue.as_str();
        self.shared.record_cancel_fence(venue, min_fresh_at)?;
        self.sim.cancel_all().await
    }
}

fn build_38_slot_portfolio(
    shared: Arc<SharedVenueFenceBook>,
) -> Vec<(
    PairBasisCoordinator<FenceCoalescingPort, FenceCoalescingPort>,
    FenceCoalescingPort,
    FenceCoalescingPort,
)> {
    let mut out = Vec::with_capacity(38);
    // 15 TradeXYZ <-> Entropy + 23 Arcus <-> TradeXYZ (exact Tokyo 38-slot topology).
    for i in 0..38 {
        let (p_spec, h_spec, pair_id) = if i < 15 {
            (
                mk_spec(
                    VenueKind::TradeXyz,
                    &format!("xyz:SYM{i}"),
                    "0.01",
                    "0.01",
                    10.0,
                ),
                mk_spec(
                    VenueKind::Entropy,
                    &format!("io:SYM{i}"),
                    "0.01",
                    "0.01",
                    10.0,
                ),
                format!("xyz_io_sym{i}"),
            )
        } else {
            (
                mk_spec(
                    VenueKind::Arcus,
                    &format!("SYM{i}-USD"),
                    "0.01",
                    "0.01",
                    5.0,
                ),
                mk_spec(
                    VenueKind::TradeXyz,
                    &format!("xyz:SYM{i}"),
                    "0.01",
                    "0.01",
                    10.0,
                ),
                format!("arcus_xyz_sym{i}"),
            )
        };
        let cfg = mk_cfg(&pair_id, p_spec.clone(), h_spec.clone(), 50.0, 200.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_book(mk_book(T0, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0, "100.00", "100.02"));
        let p = FenceCoalescingPort::new(p_sim, shared.clone());
        let h = FenceCoalescingPort::new(h_sim, shared.clone());
        let c = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        out.push((c, p, h));
    }
    out
}

#[derive(Clone)]
struct ScriptedLoopPort {
    sim: SimVenuePort,
    inject_pos: Option<Decimal>,
    reject_reduce_only: bool,
    submits: Arc<AtomicUsize>,
    acct_calls: Arc<AtomicUsize>,
}

impl ScriptedLoopPort {
    fn new(sim: SimVenuePort, inject_pos: Option<Decimal>) -> Self {
        Self {
            sim,
            inject_pos,
            reject_reduce_only: false,
            submits: Arc::new(AtomicUsize::new(0)),
            acct_calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl VenuePort for ScriptedLoopPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.sim.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let n = self.acct_calls.fetch_add(1, Ordering::SeqCst);
        if n == 1
            && let Some(pos) = self.inject_pos
        {
            self.sim.set_position(pos);
        }
        self.sim.fetch_account(now_ms).await
    }
    async fn fetch_account_since(
        &self,
        now_ms: u64,
        _min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        self.sim.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        if self.reject_reduce_only && req.reduce_only {
            self.submits.fetch_add(1, Ordering::SeqCst);
            return Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some("thin_book_ioc_miss".to_owned()),
            });
        }
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
}

#[tokio::test]
async fn prod_p0_sub_1pct_stub_never_starves_sibling_slot_in_portfolio_loop() {
    let now = SystemClock.now_unix_ms();
    let p0_spec = mk_spec(VenueKind::Arcus, "S0-USD", "0.01", "0.01", 5.0);
    let h0_spec = mk_spec(VenueKind::TradeXyz, "xyz:S0", "0.01", "0.01", 10.0);
    let p1_spec = mk_spec(VenueKind::Arcus, "S1-USD", "0.01", "0.01", 5.0);
    let h1_spec = mk_spec(VenueKind::TradeXyz, "xyz:S1", "0.01", "0.01", 10.0);
    let cfg0 = mk_cfg(
        "slot0_sub1pct",
        p0_spec.clone(),
        h0_spec.clone(),
        50.0,
        3_000.0,
    );
    let cfg1 = mk_cfg(
        "slot1_sibling",
        p1_spec.clone(),
        h1_spec.clone(),
        50.0,
        200.0,
    );
    let p0_sim = SimVenuePort::new(p0_spec, 5_000.0).unwrap();
    let h0_sim = SimVenuePort::new(h0_spec, 5_000.0).unwrap();
    let p1_sim = SimVenuePort::new(p1_spec, 500.0).unwrap();
    let h1_sim = SimVenuePort::new(h1_spec, 500.0).unwrap();
    p0_sim.set_book(mk_book(now, "100.00", "100.02"));
    h0_sim.set_book(mk_book(now, "100.00", "100.02"));
    p1_sim.set_book(mk_book(now, "100.20", "100.22"));
    h1_sim.set_book(mk_book(now, "99.98", "100.00"));
    let shutdown = ShutdownLatch::new();
    let trigger = shutdown.clone();
    let p1_watch = p1_sim.clone();
    tokio::spawn(async move {
        for _ in 0..100 {
            if p1_watch.submitted_orders().iter().any(|o| o.reduce_only)
                && p1_watch.position().is_zero()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        trigger.trigger();
    });
    let dir = std::env::temp_dir().join(format!("prod-sub1-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 15,
        max_duration_secs: Some(2),
        ..Default::default()
    };
    let _ = run_guarded_portfolio_loop_with_drain(
        "sub1pct_sibling_test",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 5_000.0,
            max_venue_margin_util: 0.9,
            max_venue_leverage: 2.0,
        },
        vec![
            (
                cfg0,
                ScriptedLoopPort::new(p0_sim.clone(), Some(d("20.01"))),
                ScriptedLoopPort::new(h0_sim.clone(), Some(d("-20.00"))),
            ),
            (
                cfg1,
                ScriptedLoopPort::new(p1_sim.clone(), Some(d("0.10"))),
                ScriptedLoopPort::new(h1_sim.clone(), Some(d("-0.10"))),
            ),
        ],
        &opts,
        shutdown,
        ShutdownLatch::new(),
        fx_one,
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        p1_sim.submitted_orders().iter().any(|o| o.reduce_only)
            && p1_sim.position().is_zero()
            && h1_sim.position().is_zero(),
        "Slot 1 sibling exit must execute unstarved while Slot 0 holds sub-1% stub"
    );
    assert!(
        p0_sim.submitted_orders().iter().all(|o| o.reduce_only),
        "Slot 0 must never open/scale-in new exposure while holding sub-1% stub"
    );
}

#[tokio::test]
async fn prod_p1_reconcile_sweep_active_respects_5ms_residual_retry_yield() {
    // Active reconcile sweep paused at Slot 1 while Slot 0 repeatedly gets IOC zero-fill
    // (`residual_retry_yield = true`): MUST sleep `opts.poll_ms.min(5)` = 5 ms between retries
    // (<= 65 submits across the 200 ms ADL window, NOT thousands of 0 ms tight-spin submits).
    let now = SystemClock.now_unix_ms();
    let submits = Arc::new(AtomicUsize::new(0));
    let mut pairs = Vec::new();
    for i in 0..3 {
        let p_spec = mk_spec(VenueKind::Arcus, &format!("SP{i}-USD"), "0.01", "0.01", 5.0);
        let h_spec = mk_spec(
            VenueKind::TradeXyz,
            &format!("xyz:SP{i}"),
            "0.01",
            "0.01",
            10.0,
        );
        let cfg = mk_cfg(
            &format!("spin_{i}"),
            p_spec.clone(),
            h_spec.clone(),
            50.0,
            200.0,
        );
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_book(mk_book(now, "100.00", "100.02"));
        h_sim.set_book(mk_book(now, "100.00", "100.02"));
        let mut p = ScriptedLoopPort::new(p_sim, (i == 0).then(|| d("0.15")));
        p.reject_reduce_only = true;
        p.submits = submits.clone();
        let h = ScriptedLoopPort::new(h_sim, None);
        pairs.push((cfg, p, h));
    }
    let dir = std::env::temp_dir().join(format!("prod-spin-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        poll_ms: 50,
        reconcile_interval_ms: 15,
        max_duration_secs: Some(2),
        ..Default::default()
    };
    let err = run_guarded_portfolio_loop_with_drain(
        "spin_test",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 200.0,
            max_venue_margin_util: 0.9,
            max_venue_leverage: 2.0,
        },
        pairs,
        &opts,
        ShutdownLatch::new(),
        ShutdownLatch::new(),
        fx_one,
    )
    .await
    .unwrap_err();
    let _ = std::fs::remove_dir_all(&dir);
    let msg = format!("{err:#}");
    assert!(msg.contains("shutdown unverified"), "unexpected err: {msg}");
    let n = submits.load(Ordering::SeqCst);
    assert!(
        (1..=65).contains(&n),
        "expected paced 5ms retries (1..=65 across 200ms SLA), got {n} submits (0ms tight spin!)"
    );
}

#[tokio::test]
async fn prod_p1_38_slot_post_429_reconcile_coalesces_fences_and_handles_read2_glitch() {
    let shared = Arc::new(SharedVenueFenceBook::default());
    let mut ports_p = Vec::with_capacity(38);
    let mut just_coords = Vec::with_capacity(38);
    for (c, p, _h) in build_38_slot_portfolio(shared.clone()) {
        ports_p.push(p);
        just_coords.push(c);
    }

    let mut tele = telemetry::PortfolioTelemetry::from_env("p38_rec", T0);
    let mut sweep = reconcile::ReconcileSweepState::default();

    // Sweep 1: 1 transient HTTP 429 on `trade_xyz` (shared by 100% of the 38 slots) marks all 38
    // slots `pending_reconcile_verification` without hammering `trade_xyz` on Slots 1..37.
    shared.set_fail_429("trade_xyz", true);
    let step1 = sweep
        .advance(&mut just_coords, &mut tele, || T0 + 1_000, || false)
        .await;
    assert!(step1.completed && step1.rate_limited && step1.first_err.is_some());
    assert!(
        just_coords
            .iter()
            .all(PairBasisCoordinator::has_pending_position_confirmation)
    );
    assert_eq!(shared.total_acct_rounds(), 0);

    // Sweep 2 (after 2s cooldown expires): `advance_pending` recovers ALL 38 pending slots in
    // EXACTLY 3 coalesced venue verification rounds (trade_xyz=1, entropy=1, arcus=1), NOT 76!
    let step2 = sweep
        .advance_pending(&mut just_coords, &mut tele, || T0 + 4_000, || false)
        .await;
    assert!(step2.completed && step2.first_err.is_none() && !step2.urgent_imbalance);
    assert!(
        !just_coords
            .iter()
            .any(PairBasisCoordinator::has_pending_position_confirmation)
    );
    assert_eq!(shared.acct_round_count("trade_xyz"), 1);
    assert_eq!(shared.acct_round_count("entropy"), 1);
    assert_eq!(shared.acct_round_count("arcus"), 1);
    assert_eq!(shared.total_acct_rounds(), 3);

    // Sweep 3: Mid-sweep Read-1 glitch on Slot 5 (TradeXYZ<->Entropy) triggers Read-2 uncached
    // confirmation (advancing `sweep_verify_fence`) which proves balanced 0/0 -> Slots 6..37 MUST
    // continue with ZERO `"account verification round superseded"` errors and coalesce cleanly!
    for c in &mut just_coords {
        c.mark_reconcile_unverified();
    }
    ports_p[5].inject_read1_glitch(d("0.50"));
    let step3 = sweep
        .advance_pending(&mut just_coords, &mut tele, || T0 + 8_000, || false)
        .await;
    assert!(
        step3.completed && step3.first_err.is_none() && !step3.urgent_imbalance,
        "mid-sweep Read-2 glitch must advance shared fence cleanly without superseded error: {step3:?}"
    );
    assert!(
        !just_coords
            .iter()
            .any(PairBasisCoordinator::has_pending_position_confirmation)
    );
    // Sweep 2 used 3 rounds; Sweep 3 uses at most 5 rounds (Read-1 xyz+io, Read-2 xyz+io, Arcus=1).
    assert!(
        shared.total_acct_rounds() <= 8,
        "expected <= 8 total coalesced rounds across 76 pending slot reads, got {}",
        shared.total_acct_rounds()
    );
}

#[tokio::test]
async fn prod_p1_38_slot_portfolio_shutdown_coalesces_flat_open_and_blocks_halted() {
    // Case A: All 38 slots flat -> 1 shared cancel round/venue (3) + 1 shared account round/venue
    // (3) = 6 total venue rounds across 38 slots (ZERO redundant second sweep).
    {
        let shared = Arc::new(SharedVenueFenceBook::default());
        let mut coords: Vec<_> = build_38_slot_portfolio(shared.clone())
            .into_iter()
            .map(|(c, _, _)| c)
            .collect();
        let (reports, errs) =
            reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0 + 10_000).await;
        assert!(errs.is_empty(), "unexpected flat shutdown errs: {errs:?}");
        assert_eq!(reports.len(), 38);
        assert!(reports.iter().all(|r| r.clean_shutdown_verified));
        assert_eq!(shared.total_cancel_rounds(), 3);
        assert_eq!(shared.total_acct_rounds(), 3);
    }

    // Case B: 5 slots open (±0.10) + 33 slots flat -> flattens all 5 open slots, then runs 1
    // post-flatten shared cancel round (3) + 1 post-flatten shared account round (3) = 6 + 6 total.
    {
        let shared = Arc::new(SharedVenueFenceBook::default());
        let raw = build_38_slot_portfolio(shared.clone());
        let mut coords = Vec::with_capacity(38);
        let mut sims = Vec::with_capacity(38);
        for (i, (c, p, h)) in raw.into_iter().enumerate() {
            if [0, 3, 14, 15, 37].contains(&i) {
                p.sim.set_position(d("0.10"));
                h.sim.set_position(d("-0.10"));
                p.sim.set_book(mk_book(T0 + 20_000, "100.00", "100.02"));
                h.sim.set_book(mk_book(T0 + 20_000, "100.00", "100.02"));
            }
            sims.push((p.sim, h.sim));
            coords.push(c);
        }
        let (reports, errs) =
            reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0 + 20_000).await;
        assert!(errs.is_empty(), "unexpected open shutdown errs: {errs:?}");
        assert!(reports.iter().all(|r| r.clean_shutdown_verified));
        assert!(
            sims.iter()
                .all(|(p, h)| p.position().is_zero() && h.position().is_zero())
        );
        assert_eq!(shared.total_cancel_rounds(), 6);
        assert_eq!(shared.total_acct_rounds(), 6);
    }

    // Case C: 1 halted uncertain slot with residual + 37 flat slots -> halted slot is NEVER
    // auto-flattened and fails closed, while 37 flat slots verify cleanly in 3 + 3 total rounds.
    {
        let shared = Arc::new(SharedVenueFenceBook::default());
        let raw = build_38_slot_portfolio(shared.clone());
        let mut coords = Vec::with_capacity(38);
        let mut halted_sim = None;
        for (i, (mut c, p, h)) in raw.into_iter().enumerate() {
            if i == 17 {
                // Force coordinator into halted uncertain state holding +0.10.
                p.sim.set_position(d("0.10"));
                p.sim.set_book(mk_book(T0 + 25_000, "100.00", "100.02"));
                h.sim.set_book(mk_book(T0 + 25_000, "100.00", "100.02"));
                p.sim.push_outcome(SimOrderOutcome::UncertainTimeout);
                c.reconcile_from_venues(T0 + 24_900).await.unwrap();
                let _ = c
                    .step_live(&VirtualClock::new(T0 + 25_000), fx_one, |_| None)
                    .await
                    .unwrap();
                assert!(c.is_halted());
                halted_sim = Some(p.sim);
            }
            coords.push(c);
        }
        let prev = Instant::now();
        let acct_before = shared.total_acct_rounds();
        let cancel_before = shared.total_cancel_rounds();
        let (reports, errs) =
            reconcile::shutdown_and_verify_portfolio(&mut coords, Some(prev), || T0 + 30_000).await;
        assert_eq!(
            errs.len(),
            1,
            "only the halted residual slot must fail: {errs:?}"
        );
        assert!(errs[0].contains("arcus_xyz_sym17"));
        assert!(!reports[17].clean_shutdown_verified);
        assert_eq!(
            reports.iter().filter(|r| r.clean_shutdown_verified).count(),
            37
        );
        assert_eq!(halted_sim.unwrap().position(), d("0.10"));
        assert_eq!(shared.total_cancel_rounds() - cancel_before, 3);
        assert_eq!(shared.total_acct_rounds() - acct_before, 3);
    }
}

async fn step_sim(
    c: &mut PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    ts: u64,
) -> PairStepOutcome {
    c.step_live(&VirtualClock::new(ts), fx_one, |_| None)
        .await
        .unwrap()
}

#[tokio::test]
async fn carbon_r6_p1_1_boundary_tail_unfeasible_handoff_and_thin_book_guard() {
    let p_spec = mk_spec(VenueKind::Arcus, "R6W-USD", "0.01", "0.01", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:R6W", "0.01", "0.01", 10.0);
    let cfg = mk_cfg("r6_wedge", p_spec.clone(), h_spec.clone(), 50.0, 500.0);
    let (p_sim, h_sim) = (
        SimVenuePort::new(p_spec, 5_000.0).unwrap(),
        SimVenuePort::new(h_spec, 5_000.0).unwrap(),
    );
    let set_b = |ts, pb, pa, hb, ha| {
        p_sim.set_book(mk_book(ts, pb, pa));
        h_sim.set_book(mk_book(ts, hb, ha));
    };
    let mk_c = |c: PairBasisConfig| {
        PairBasisCoordinator::new(
            c,
            p_sim.clone(),
            h_sim.clone(),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap()
    };
    let unfeasible = PairStepOutcome::Hold {
        reason: "pair_order_unfeasible_under_venue_limits".to_owned(),
    };
    let t1 = T0 + 200;
    // 1. Both >1% (-0.10,+0.11 @ $100) and <=1% Balanced (-1.00,+1.01 @ $10): pass 8 bps ($10.007)
    // but fail 25 bps unwind ($9.990) -> latch, survive unchanged reconcile, full-close to (0,0).
    for (p_pos, h_pos, pb, pa, hb, ha) in [
        ("-0.10", "0.11", "99.80", "99.82", "100.15", "100.17"),
        ("-1.00", "1.01", "9.980", "9.982", "10.015", "10.017"),
    ] {
        p_sim.set_position(d(p_pos));
        h_sim.set_position(d(h_pos));
        let mut c = mk_c(cfg.clone());
        c.reconcile_from_venues(T0 + 100).await.unwrap();
        set_b(t1, pb, pa, hb, ha);
        assert_eq!(step_sim(&mut c, t1).await, unfeasible);
        assert_eq!(c.confirmed_unplanned_residual_since_ms(), Some(t1));
        c.reconcile_from_venues(t1 + 5).await.unwrap();
        assert_eq!(c.confirmed_unplanned_residual_since_ms(), Some(t1));
        set_b(t1 + 10, pb, pa, hb, ha);
        assert!(
            matches!(step_sim(&mut c, t1 + 10).await, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d(h_pos))
        );
        set_b(t1 + 20, pb, pa, hb, ha);
        assert!(
            matches!(step_sim(&mut c, t1 + 20).await, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d(p_pos).abs())
        );
        assert!(p_sim.position().is_zero() && h_sim.position().is_zero() && !c.is_halted());
    }

    // 2. Thin-book flicker on (-0.52, +0.53) (p_vis=0.10 < structural 0.49) MUST NOT latch.
    p_sim.set_position(d("-0.52"));
    h_sim.set_position(d("0.53"));
    let mut c2 = mk_c(cfg);
    c2.reconcile_from_venues(T0 + 100).await.unwrap();
    p_sim.set_book(
        NormalizedLegBook::from_l1(t1, t1, d("99.80"), d("0.10"), d("99.82"), d("0.10")).unwrap(),
    );
    h_sim.set_book(mk_book(t1, "100.15", "100.17"));
    assert_eq!(step_sim(&mut c2, t1).await, unfeasible);
    assert!(c2.confirmed_unplanned_residual_since_ms().is_none());
    set_b(t1 + 300, "99.80", "99.82", "100.15", "100.17");
    assert!(
        matches!(step_sim(&mut c2, t1 + 300).await, PairStepOutcome::PairedExecuted { kind: "exit", first_filled, .. } if first_filled == d("0.49"))
    );
    assert_eq!(
        (p_sim.position(), h_sim.position()),
        (d("-0.03"), d("0.04"))
    );
}

#[path = "pair_basis_portfolio_stop_tests.rs"]
mod stop_tests;
