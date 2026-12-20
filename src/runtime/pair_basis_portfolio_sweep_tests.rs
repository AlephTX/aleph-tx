use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::pair_basis_runner::run_guarded_pair_loop_with_clock;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus,
};
use crate::strategy::basis_core::NormalizedLegBook;
use aleph_domain::{Clock, VirtualClock};
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const T0: u64 = 1_797_200_000_000;

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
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
        step_size: Decimal::new(1, 2),
        min_order_size: Decimal::new(1, 2),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_pair_cfg(
    pair_id: &str,
    p_venue: VenueKind,
    p_mkt: &str,
    h_venue: VenueKind,
    h_mkt: &str,
) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: pair_id.to_owned(),
        primary: mk_spec(p_venue, p_mkt),
        hedge: mk_spec(h_venue, h_mkt),
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: true,
        clip_usd: 20.0,
        max_notional_usd: 80.0,
        max_order_usd: 50.0,
        max_total_notional_usd: 80.0,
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

fn l1_book(ts: u64, bid_cents: i64, ask_cents: i64) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        ts,
        ts,
        Decimal::new(bid_cents, 2),
        Decimal::TEN,
        Decimal::new(ask_cents, 2),
        Decimal::TEN,
    )
    .expect("valid l1 book")
}

#[derive(Clone, Copy)]
struct MockPortState {
    bid: Decimal,
    ask: Decimal,
    pos: Decimal,
    eq: f64,
    partial_reduce_ratio: Option<Decimal>,
}

#[derive(Clone)]
struct LiveLoopMockPort {
    spec: VenueMarketSpec,
    state: Arc<Mutex<MockPortState>>,
}

impl LiveLoopMockPort {
    fn new(spec: VenueMarketSpec, bid_cents: i64, ask_cents: i64) -> Self {
        Self {
            spec,
            state: Arc::new(Mutex::new(MockPortState {
                bid: Decimal::new(bid_cents, 2),
                ask: Decimal::new(ask_cents, 2),
                pos: Decimal::ZERO,
                eq: 200.0,
                partial_reduce_ratio: None,
            })),
        }
    }
}

#[async_trait]
impl VenuePort for LiveLoopMockPort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        let s = *self.state.lock().unwrap();
        NormalizedLegBook::from_l1(now_ms, now_ms, s.bid, Decimal::TEN, s.ask, Decimal::TEN)
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let s = *self.state.lock().unwrap();
        Ok(VenueAccountState {
            equity_usd: s.eq,
            available_margin_usd: s.eq,
            position_qty: s.pos,
            open_orders_count: 0,
            observed_at_ms: now_ms,
            is_authoritative: true,
        })
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let mut g = self.state.lock().unwrap();
        let px = if req.is_buy { g.ask } else { g.bid };
        let fill = if req.reduce_only
            && let Some(ratio) = g.partial_reduce_ratio.take()
        {
            (req.qty * ratio)
                .round_dp_with_strategy(2, rust_decimal::RoundingStrategy::ToZero)
                .max(self.spec.step_size)
                .min(req.qty)
        } else {
            req.qty
        };
        g.pos += if req.is_buy { fill } else { -fill };
        Ok(VenueOrderResult {
            client_order_id: req.client_order_id.clone(),
            exchange_order_id: Some("mock-oid".to_owned()),
            status: if fill < req.qty {
                VenueOrderStatus::PartialFill
            } else {
                VenueOrderStatus::Filled
            },
            filled_qty: fill,
            avg_fill_price: Some(px),
            reason: None,
        })
    }
    async fn cancel_all(&self) -> Result<usize> {
        Ok(0)
    }
}

#[tokio::test]
async fn r337_portfolio_resumable_sweep_4_case_matrix_and_partial_reservice() {
    #[derive(Clone)]
    struct RunnerPort {
        slot: usize,
        all: Arc<Vec<LiveLoopMockPort>>,
        first_lost: bool,
        second_lost: bool,
        partial_first: bool,
        latch: ShutdownLatch,
        seen: Arc<Mutex<Stats>>,
    }
    #[derive(Default, Clone, Debug)]
    struct Stats {
        reads: [usize; 4],
        started: bool,
        a_reduces: usize,
        b_adds: usize,
        b_reduces: usize,
        b_reads_at_action: usize,
        b_net: Decimal,
        a_net: Decimal,
    }
    #[async_trait]
    impl VenuePort for RunnerPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.all[self.slot].spec()
        }
        async fn fetch_book(&self, t: u64) -> Result<NormalizedLegBook> {
            // Establish exactly one initial clip per slot. A slow journal can
            // push its sibling's first entry past a checkpoint. Hold the
            // already paired slot at a neutral spread until both are ready.
            if self.slot % 2 == 1
                && !self.seen.lock().unwrap().started
                && !self.all[self.slot].state.lock().unwrap().pos.is_zero()
            {
                return Ok(l1_book(t, 10000, 10002));
            }
            self.all[self.slot].fetch_book(t).await
        }
        async fn fetch_account(&self, t: u64) -> Result<VenueAccountState> {
            {
                let mut s = self.seen.lock().unwrap();
                s.reads[self.slot] += 1;
                if self.slot == 0
                    && !s.started
                    && s.reads[0] > 1
                    && self
                        .all
                        .iter()
                        .all(|p| !p.state.lock().unwrap().pos.is_zero())
                {
                    s.started = true;
                    if self.first_lost {
                        self.all[1].state.lock().unwrap().pos = Decimal::ZERO;
                        if self.partial_first {
                            self.all[0].state.lock().unwrap().partial_reduce_ratio =
                                Some(Decimal::new(5, 1));
                        }
                    }
                    if self.second_lost {
                        self.all[3].state.lock().unwrap().pos = Decimal::ZERO;
                    }
                    for i in [1, 3] {
                        let mut v = self.all[i].state.lock().unwrap();
                        v.bid = Decimal::new(if i == 1 { 10000 } else { 10020 }, 2);
                        v.ask = v.bid + Decimal::new(2, 2);
                    }
                }
            }
            self.all[self.slot].fetch_account(t).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            let result = self.all[self.slot].submit_order(req).await?;
            if !self.latch.is_triggered() {
                let mut s = self.seen.lock().unwrap();
                if s.started {
                    if self.slot == 0 && req.reduce_only {
                        s.a_reduces += 1;
                        s.a_net = self.all[0].state.lock().unwrap().pos
                            + self.all[1].state.lock().unwrap().pos;
                    }
                    if self.slot >= 2 {
                        if req.reduce_only {
                            s.b_reduces += 1;
                        } else {
                            s.b_adds += 1;
                        }
                        s.b_reads_at_action = s.reads[2].saturating_sub(1);
                        let p = self.all[2].state.lock().unwrap().pos;
                        let h = self.all[3].state.lock().unwrap().pos;
                        s.b_net = p + h;
                        if s.b_adds == 2 || s.b_reduces > 0 {
                            self.latch.trigger();
                        }
                    }
                }
            }
            Ok(result)
        }
        async fn cancel_all(&self) -> Result<usize> {
            Ok(0)
        }
    }

    let scenarios = [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, true, false),
        (true, true, true), // partial reduce on slot A -> immediate re-service -> resume slot B
    ];
    for (first_lost, second_lost, partial_first) in scenarios {
        let latch = ShutdownLatch::new();
        let seen = Arc::new(Mutex::new(Stats::default()));
        let mut ports = Vec::new();
        let mut cfgs = Vec::new();
        for i in 0..2 {
            let cfg = mk_pair_cfg(
                &format!("model{i}"),
                VenueKind::TradeXyz,
                &format!("xyz:TEST{i}"),
                VenueKind::Entropy,
                &format!("io:TEST{i}"),
            );
            ports.push(LiveLoopMockPort::new(cfg.primary.clone(), 9998, 10000));
            ports.push(LiveLoopMockPort::new(cfg.hedge.clone(), 10020, 10022));
            cfgs.push(cfg);
        }
        let all = Arc::new(ports);
        let wrap = |slot| RunnerPort {
            slot,
            all: all.clone(),
            first_lost,
            second_lost,
            partial_first,
            latch: latch.clone(),
            seen: seen.clone(),
        };
        let slots = cfgs
            .into_iter()
            .enumerate()
            .map(|(i, c)| (c, wrap(2 * i), wrap(2 * i + 1)))
            .collect();
        let dir = std::env::temp_dir().join(format!("r337-loop-{}", uuid::Uuid::new_v4()));
        let opts = PairBasisRunOptions {
            env_files: vec![],
            state_dir: dir.clone(),
            confirm_live_canary: true,
            // Allow room for fsync without relying on its exact duration.
            poll_ms: 25,
            reconcile_interval_ms: 25,
            max_duration_secs: Some(3),
        };
        let out = run_guarded_portfolio_loop_with_caps(
            "r337_model",
            PortfolioRiskCaps {
                portfolio_max_notional_usd: 160.0,
                max_venue_margin_util: 0.70,
                max_venue_leverage: 1.5,
            },
            slots,
            &opts,
            latch,
            |_, _, t| Some(FxQuote::new(1.0, 1.0, t)),
        )
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let s = seen.lock().unwrap().clone();
        assert!(
            s.started && out.all_clean_shutdown_verified,
            "case=({first_lost},{second_lost},{partial_first}) stats={s:?} out={out:?}"
        );
        if first_lost {
            let min_a = if partial_first { 2 } else { 1 };
            assert!(
                s.a_reduces >= min_a && s.a_net.is_zero(),
                "slot A must fully emergency-reduce first: {s:?}"
            );
        }
        if second_lost {
            assert!(
                s.b_reads_at_action >= 1 && s.b_adds == 0 && s.b_reduces >= 1 && s.b_net.is_zero(),
                "slot B must reconcile & reduce with 0 new orders and 0 net delta: {s:?}"
            );
        } else {
            assert_eq!(s.b_reduces, 0);
            assert_eq!(s.b_adds, 2);
            assert!(s.b_net.is_zero());
        }
    }
}

#[tokio::test]
async fn r337_reconcile_sweep_state_resumes_dedups_429_honors_shutdown_and_sibling_residual_gate() {
    #[derive(Clone)]
    struct FaultAccountPort {
        sim: SimVenuePort,
        fail_msg: Arc<Mutex<Option<String>>>,
    }
    #[async_trait]
    impl VenuePort for FaultAccountPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, t: u64) -> Result<NormalizedLegBook> {
            self.sim.fetch_book(t).await
        }
        async fn fetch_account(&self, t: u64) -> Result<VenueAccountState> {
            if let Some(msg) = self.fail_msg.lock().unwrap().clone() {
                anyhow::bail!(msg);
            }
            self.sim.fetch_account(t).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }

    let mk_slot = |id: &str, pv: VenueKind, pm: &str, hv: VenueKind, hm: &str| {
        let cfg = mk_pair_cfg(id, pv, pm, hv, hm);
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
        let p_err = Arc::new(Mutex::new(None));
        let h_err = Arc::new(Mutex::new(None));
        let p = FaultAccountPort {
            sim: p_sim.clone(),
            fail_msg: p_err.clone(),
        };
        let h = FaultAccountPort {
            sim: h_sim.clone(),
            fail_msg: h_err.clone(),
        };
        let coord = PairBasisCoordinator::new(cfg, p, h, 400.0, utc_day_from_ms(T0), None).unwrap();
        (coord, p_sim, h_sim, p_err, h_err)
    };

    let (mut c0, p0, h0, _, _) = mk_slot(
        "s0",
        VenueKind::TradeXyz,
        "xyz:S0",
        VenueKind::Entropy,
        "io:S0",
    );
    let (mut c1, p1, _h1, p1_err, _) = mk_slot(
        "s1",
        VenueKind::TradeXyz,
        "xyz:S1",
        VenueKind::Entropy,
        "io:S1",
    );
    let (mut c2, p2, _h2, _, _) =
        mk_slot("s2", VenueKind::Arcus, "S2-USD", VenueKind::Bulk, "S2-USD");
    let (mut c3, p3, _h3, _, _) = mk_slot(
        "s3",
        VenueKind::TradeXyz,
        "xyz:S3",
        VenueKind::Entropy,
        "io:S3",
    );
    p0.set_position(Decimal::new(2, 1));
    h0.set_position(Decimal::new(-2, 1));
    for c in [&mut c0, &mut c1, &mut c2, &mut c3] {
        c.reconcile_from_venues(T0).await.unwrap();
    }
    // Slot 0 loses hedge; slot 1 returns 429 on primary; slot 2 is on independent healthy venues;
    // slot 3 shares trade_xyz so failed_venues dedup must skip it after slot 1.
    h0.set_position(Decimal::ZERO);
    *p1_err.lock().unwrap() = Some("trade_xyz primary HTTP 429 rate limit".to_owned());

    let mut coords = vec![c0, c1, c2, c3];
    let mut tele = telemetry::PortfolioTelemetry::from_env("sweep_dedup", T0 + 100);
    let mut sweep = reconcile::ReconcileSweepState::default();

    // Pass 1: slot 0 confirms unplanned residual -> yields immediately at next_slot_idx = 1.
    let step1 = sweep
        .advance(&mut coords, &mut tele, || T0 + 100, || false)
        .await;
    assert!(step1.urgent_imbalance && !step1.completed && !step1.resumed);
    assert!(sweep.is_active());
    assert_eq!(sweep.next_slot_idx(), Some(1));
    let s0_queries_after_p1 = p0.account_queries();
    assert_eq!(p1.account_queries(), 1);
    assert_eq!(p2.account_queries(), 1);
    assert_eq!(p3.account_queries(), 1);

    // SiblingBudgetSnapshot must flag confirmed_unplanned_residual while slot 0 holds residual.
    let sib = SiblingBudgetSnapshot::capture(&coords, 2, "arcus", "bulk");
    assert!(sib.confirmed_unplanned_residual);

    // should_stop() mid-sweep pauses cleanly without advancing next_slot_idx.
    let paused = sweep
        .advance(&mut coords, &mut tele, || T0 + 105, || true)
        .await;
    assert!(!paused.completed && paused.resumed);
    assert_eq!(sweep.next_slot_idx(), Some(1));

    // Pass 2: resumes at slot 1 (NEVER re-reads slot 0), records 429 on trade_xyz, still queries
    // independent slot 2 (arcus/bulk), skips slot 3 (trade_xyz dedup), and completes cleanly.
    let step2 = sweep
        .advance(&mut coords, &mut tele, || T0 + 110, || false)
        .await;
    assert!(step2.completed && step2.resumed && step2.rate_limited);
    assert!(
        step2
            .first_err
            .as_deref()
            .is_some_and(|e| e.contains("429"))
    );
    assert!(!sweep.is_active());
    assert_eq!(sweep.next_slot_idx(), None);
    assert_eq!(
        p0.account_queries(),
        s0_queries_after_p1,
        "slot 0 must never be re-queried on resumed sweep"
    );
    assert_eq!(
        p2.account_queries(),
        2,
        "healthy Arcus/Bulk slot must still reconcile"
    );
    assert_eq!(
        p3.account_queries(),
        1,
        "trailing TradeXyz slot must stay deduplicated by failed_venues"
    );
}

#[tokio::test]
async fn r337_single_pair_runner_excludes_account_rtt_skips_poll_sleep_and_enforces_200ms_boundary()
{
    #[derive(Clone)]
    struct SlowConfirmPort {
        sim: SimVenuePort,
        clock: VirtualClock,
        rtt_ms: u64,
        trigger_loss_on_read: usize,
        reads: Arc<AtomicUsize>,
        latch: Option<ShutdownLatch>,
        reduced: Arc<AtomicBool>,
    }
    #[async_trait]
    impl VenuePort for SlowConfirmPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
            let mut b = self.sim.fetch_book(now_ms).await?;
            b.source_ms = now_ms;
            b.receipt_ms = now_ms;
            Ok(b)
        }
        async fn fetch_account(&self, _now_ms: u64) -> Result<VenueAccountState> {
            let n = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.trigger_loss_on_read {
                self.sim.set_position(Decimal::new(2, 1));
            }
            if n >= self.trigger_loss_on_read {
                self.clock.advance_ms(self.rtt_ms);
            }
            self.sim.fetch_account(self.clock.now_unix_ms()).await
        }
        async fn fetch_account_since(
            &self,
            _now_ms: u64,
            _min_fresh_at: std::time::Instant,
        ) -> Result<VenueAccountState> {
            self.clock.advance_ms(self.rtt_ms);
            self.sim.fetch_account(self.clock.now_unix_ms()).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            let res = self.sim.submit_order(req).await?;
            if req.reduce_only && res.filled_qty > Decimal::ZERO {
                self.reduced.store(true, Ordering::SeqCst);
                if let Some(l) = &self.latch {
                    l.trigger();
                }
            }
            Ok(res)
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }

    // 1) Full single-pair runner with VirtualClock and RTT=110ms (2*RTT=220ms > 200ms SLA) + poll=100ms.
    for rtt_ms in [51_u64, 110_u64] {
        let mut cfg = mk_pair_cfg(
            "rclock_pair",
            VenueKind::Arcus,
            "SYNTH-USD",
            VenueKind::TradeXyz,
            "xyz:SYNTH",
        );
        cfg.max_order_usd = 30.0;
        let clk = VirtualClock::new(T0);
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        p_sim.set_book(l1_book(T0, 10010, 10012));
        h_sim.set_book(l1_book(T0, 10000, 10002));
        let latch = ShutdownLatch::new();
        let reduced = Arc::new(AtomicBool::new(false));
        let p = SlowConfirmPort {
            sim: p_sim.clone(),
            clock: clk.clone(),
            rtt_ms,
            trigger_loss_on_read: 2,
            reads: Arc::new(AtomicUsize::new(0)),
            latch: Some(latch.clone()),
            reduced: reduced.clone(),
        };
        let dir = std::env::temp_dir().join(format!("r337-rclock-{}", uuid::Uuid::new_v4()));
        let opts = PairBasisRunOptions {
            env_files: vec![],
            state_dir: dir.clone(),
            confirm_live_canary: true,
            poll_ms: 100,
            reconcile_interval_ms: 1,
            max_duration_secs: Some(3),
        };
        let report =
            run_guarded_pair_loop_with_clock(cfg, p, h_sim.clone(), &opts, latch, &clk, |ts| {
                Some(FxQuote::new(1.0, 1.0, ts))
            })
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            reduced.load(Ordering::SeqCst),
            "rtt={rtt_ms}: emergency reduce must fire without false ADL halt"
        );
        assert_eq!(report.stop_reason, "shutdown_signal");
        assert!(report.clean_shutdown_verified);
        assert!(p_sim.position().is_zero());
    }

    // 2) Exact 200ms vs 201ms ADL SLA boundary after sampled reconcile confirmation.
    for (wait_ms, expect_halt) in [(200_u64, false), (201_u64, true)] {
        let mut cfg = mk_pair_cfg(
            "rclock_edge",
            VenueKind::Arcus,
            "SYNTH-USD",
            VenueKind::TradeXyz,
            "xyz:SYNTH",
        );
        cfg.max_order_usd = 30.0;
        let clk = VirtualClock::new(T0);
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        let p = SlowConfirmPort {
            sim: p_sim.clone(),
            clock: clk.clone(),
            rtt_ms: 110,
            trigger_loss_on_read: 1,
            reads: Arc::new(AtomicUsize::new(0)),
            latch: None,
            reduced: Arc::new(AtomicBool::new(false)),
        };
        let mut coord =
            PairBasisCoordinator::new(cfg, p, h_sim.clone(), 1000.0, utc_day_from_ms(T0), None)
                .unwrap();
        coord
            .reconcile_from_venues_sampled(|| clk.now_unix_ms())
            .await
            .unwrap();
        assert_eq!(
            coord.core().unplanned_residual_since_ms(),
            Some(T0 + 220),
            "residual timer must start AFTER both RTT reads"
        );
        clk.advance_ms(wait_ms);
        let t = clk.now_unix_ms();
        p_sim.set_book(l1_book(t, 10010, 10012));
        h_sim.set_book(l1_book(t, 10000, 10002));
        let out = coord
            .step_live(&clk, |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)), |_| None)
            .await
            .unwrap();
        if expect_halt {
            assert!(
                matches!(out, PairStepOutcome::HaltedRisk { .. }) && coord.is_halted(),
                "wait={wait_ms} must breach 200ms SLA: {out:?}"
            );
        } else {
            assert!(
                matches!(out, PairStepOutcome::SingleLegReduced { filled, .. } if filled == Decimal::new(2, 1))
                    && !coord.is_halted()
                    && p_sim.position().is_zero(),
                "wait={wait_ms} must still emergency-reduce: {out:?}"
            );
        }
    }
}

#[tokio::test]
async fn portfolio_isolates_newly_created_residual_from_slow_sibling_slot_inside_200ms_sla() {
    #[derive(Clone)]
    struct SlowSiblingPort {
        sim: SimVenuePort,
        sleep_book_ms: u64,
        book_calls: Arc<AtomicUsize>,
        latch: Option<ShutdownLatch>,
        reduced: Arc<AtomicBool>,
    }
    #[async_trait]
    impl VenuePort for SlowSiblingPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
            self.book_calls.fetch_add(1, Ordering::SeqCst);
            if self.sleep_book_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.sleep_book_ms)).await;
            }
            let b = self.sim.fetch_book(now_ms).await?;
            NormalizedLegBook::from_l1(now_ms, now_ms, b.bid_px, b.bid_sz, b.ask_px, b.ask_sz)
        }
        async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
            self.sim.fetch_account(now_ms).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            let res = self.sim.submit_order(req).await?;
            if req.reduce_only && res.filled_qty > Decimal::ZERO && self.sim.position().is_zero() {
                self.reduced.store(true, Ordering::SeqCst);
                if let Some(l) = &self.latch {
                    l.trigger();
                }
            }
            Ok(res)
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }

    let latch = ShutdownLatch::new();
    let cfg_a = mk_pair_cfg(
        "iso_a",
        VenueKind::TradeXyz,
        "xyz:ISOA",
        VenueKind::Entropy,
        "io:ISOA",
    );
    let cfg_b = mk_pair_cfg(
        "iso_b",
        VenueKind::TradeXyz,
        "xyz:ISOB",
        VenueKind::Entropy,
        "io:ISOB",
    );
    let pa = SimVenuePort::new(cfg_a.primary.clone(), 500.0).unwrap();
    let ha = SimVenuePort::new(cfg_a.hedge.clone(), 500.0).unwrap();
    let pb = SimVenuePort::new(cfg_b.primary.clone(), 500.0).unwrap();
    let hb = SimVenuePort::new(cfg_b.hedge.clone(), 500.0).unwrap();
    for (p, h) in [(&pa, &ha), (&pb, &hb)] {
        p.set_book(l1_book(T0, 9998, 10000));
        h.set_book(l1_book(T0, 10020, 10022));
    }
    use crate::runtime::venue_port::adapters::SimOrderOutcome;
    pa.push_outcome(SimOrderOutcome::FillFull);
    ha.push_outcome(SimOrderOutcome::Reject("leg2_miss".to_owned()));
    pa.push_outcome(SimOrderOutcome::Reject("unwind_miss".to_owned()));
    pa.push_outcome(SimOrderOutcome::FillFull);

    let reduced = Arc::new(AtomicBool::new(false));
    let b_calls = Arc::new(AtomicUsize::new(0));
    let wrap = |sim: SimVenuePort, sleep_book_ms, book_calls, l| SlowSiblingPort {
        sim,
        sleep_book_ms,
        book_calls,
        latch: l,
        reduced: reduced.clone(),
    };
    let dir = std::env::temp_dir().join(format!("iso-res-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        poll_ms: 150,
        reconcile_interval_ms: 30_000,
        max_duration_secs: Some(3),
        ..PairBasisRunOptions::default()
    };
    let z = Arc::new(AtomicUsize::new(0));
    let out = run_guarded_portfolio_loop_with_caps(
        "iso_port",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 160.0,
            max_venue_margin_util: 0.70,
            max_venue_leverage: 1.5,
        },
        vec![
            (
                cfg_a,
                wrap(pa, 0, z.clone(), Some(latch.clone())),
                wrap(ha, 0, z, None),
            ),
            (
                cfg_b,
                wrap(pb, 260, b_calls.clone(), None),
                wrap(hb, 260, b_calls.clone(), None),
            ),
        ],
        &opts,
        latch,
        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
    )
    .await
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(reduced.load(Ordering::SeqCst) && b_calls.load(Ordering::SeqCst) == 0);
    assert_eq!(out.stop_reason, "shutdown_signal");
    assert!(out.all_clean_shutdown_verified);
}
