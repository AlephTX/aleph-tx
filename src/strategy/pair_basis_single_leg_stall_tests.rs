use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult, VenuePort,
};
use aleph_domain::{Clock, SystemClock, VirtualClock};
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

const T0: u64 = 1_797_200_000_000;

impl PairBasisCoordinator<SimVenuePort, SimVenuePort> {
    /// Freeze both clocks for exact persistence boundaries. Live clock and
    /// slow-port paths below deliberately keep measuring elapsed time.
    pub(crate) async fn step_virtual(
        &mut self,
        now_ms: u64,
        fx: Option<FxQuote>,
        regime: SessionRegime,
    ) -> Result<PairStepOutcome> {
        self.step_sampled(
            &VirtualClock::new(now_ms),
            false,
            &mut |_| Inputs { now_ms, regime, fx },
            &mut |_, _| None,
        )
        .await
    }
}

fn fx_one(_: &str, _: &str, ts: u64) -> Option<FxQuote> {
    Some(FxQuote::new(1.0, 1.0, ts))
}

fn book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        ts,
        ts,
        bid.parse().unwrap(),
        Decimal::new(100, 0),
        ask.parse().unwrap(),
        Decimal::new(100, 0),
    )
    .unwrap()
}

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps: if venue == VenueKind::Arcus { 0.0 } else { 0.30 },
        taker_fee_bps: if venue == VenueKind::Arcus {
            2.25
        } else {
            0.90
        },
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 3),
        min_order_size: Decimal::new(1, 3),
        min_order_notional_usd: 5.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_cfg(primary: VenueMarketSpec, hedge: VenueMarketSpec) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: format!("stall_{}_{}", primary.venue, hedge.venue),
        primary,
        hedge,
        entry_bp: 10.0,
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

#[derive(Clone, Copy)]
enum BookDelayMode {
    Immediate,
    SleepMs(u64),
    NeverReturn,
}

#[derive(Clone)]
struct ControlledBookPort {
    sim: SimVenuePort,
    mode: BookDelayMode,
    has_fast_feed: bool,
    fetch_calls: Arc<AtomicUsize>,
    fail_account: Arc<AtomicBool>,
    fail_confirm: Arc<AtomicBool>,
}

impl ControlledBookPort {
    fn new(sim: SimVenuePort, mode: BookDelayMode) -> Self {
        Self {
            sim,
            mode,
            has_fast_feed: false,
            fetch_calls: Arc::new(AtomicUsize::new(0)),
            fail_account: Arc::new(AtomicBool::new(false)),
            fail_confirm: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl VenuePort for ControlledBookPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    fn has_fast_book_feed(&self) -> bool {
        self.has_fast_feed
    }
    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        if self.has_fast_feed {
            self.sim.try_read_fast_book(now_ms)
        } else {
            None
        }
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.fetch_calls.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            BookDelayMode::Immediate => self.sim.fetch_book(now_ms).await,
            BookDelayMode::SleepMs(ms) => {
                if ms > 0 {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                self.sim.fetch_book(now_ms).await
            }
            BookDelayMode::NeverReturn => std::future::pending::<Result<NormalizedLegBook>>().await,
        }
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        if self.fail_account.load(Ordering::SeqCst) {
            anyhow::bail!("simulated_429_rate_limit");
        }
        self.sim.fetch_account(now_ms).await
    }
    async fn fetch_account_since(
        &self,
        now_ms: u64,
        _min_fresh_at: std::time::Instant,
    ) -> Result<VenueAccountState> {
        if self.fail_confirm.load(Ordering::SeqCst) {
            anyhow::bail!("confirm_read_failed");
        }
        self.sim.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
}

#[tokio::test]
async fn r95_p1_1_slow_or_hung_flat_leg_never_blocks_confirmed_single_leg_reduce() {
    let clk = SystemClock;
    for held_p in [true, false] {
        for flat_book_present in [true, false] {
            for mode in [
                BookDelayMode::Immediate,
                BookDelayMode::SleepMs(240),
                BookDelayMode::NeverReturn,
            ] {
                let p_spec = mk_spec(VenueKind::Arcus, "TEST-USD");
                let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:TEST");
                let cfg = mk_cfg(p_spec.clone(), h_spec.clone());
                let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
                let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
                let (held, flat) = if held_p {
                    (&p_sim, &h_sim)
                } else {
                    (&h_sim, &p_sim)
                };
                held.set_position(Decimal::new(1, 1));
                let now = clk.now_unix_ms();
                let p_port = ControlledBookPort::new(
                    p_sim.clone(),
                    if held_p {
                        BookDelayMode::Immediate
                    } else {
                        mode
                    },
                );
                let h_port = ControlledBookPort::new(
                    h_sim.clone(),
                    if held_p {
                        mode
                    } else {
                        BookDelayMode::Immediate
                    },
                );
                let mut c = PairBasisCoordinator::new(
                    cfg,
                    p_port,
                    h_port,
                    1_000.0,
                    utc_day_from_ms(now),
                    None,
                )
                .unwrap();
                c.reconcile_from_venues_sampled(|| clk.now_unix_ms())
                    .await
                    .unwrap();
                assert!(c.confirmed_unplanned_residual_since_ms().is_some());

                let t = clk.now_unix_ms();
                held.set_book(book(t, "100.00", "100.02"));
                if flat_book_present {
                    flat.set_book(book(t, "100.00", "100.02"));
                }
                let started = std::time::Instant::now();
                let out = tokio::time::timeout(
                    Duration::from_millis(120),
                    c.step_live(&clk, fx_one, |_| None),
                )
                .await
                .expect("slow/hung flat leg must never hang step_live")
                .unwrap();
                assert!(
                    started.elapsed() < Duration::from_millis(100),
                    "held_p={held_p} flat_book={flat_book_present} took {:?}",
                    started.elapsed()
                );
                assert!(
                    matches!(out, PairStepOutcome::SingleLegReduced { filled, .. } if filled == Decimal::new(1, 1)),
                    "expected immediate single-leg reduce, got {out:?}"
                );
                assert_eq!(held.submitted_orders().len(), 1);
                assert!(held.submitted_orders()[0].reduce_only);
                assert!(held.position().is_zero());
                assert!(!c.is_halted());
                // Flat leg watermark MUST NOT advance when flat leg was not read.
                if !matches!(mode, BookDelayMode::Immediate) {
                    if held_p {
                        assert_eq!(c.book_order.hedge_quote.max_receipt_ms, 0);
                    } else {
                        assert_eq!(c.book_order.primary_quote.max_receipt_ms, 0);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn r95_p1_1_live_shm_flat_leg_never_triggers_async_rest_when_shm_is_stale() {
    for held_p in [true, false] {
        let p_spec = mk_spec(VenueKind::Arcus, "SHM-USD");
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:SHM");
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone());
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        let (held, _flat) = if held_p {
            (&p_sim, &h_sim)
        } else {
            (&h_sim, &p_sim)
        };
        held.set_position(Decimal::new(1, 1));
        let mut p_port = ControlledBookPort::new(
            p_sim.clone(),
            if held_p {
                BookDelayMode::Immediate
            } else {
                BookDelayMode::NeverReturn
            },
        );
        let mut h_port = ControlledBookPort::new(
            h_sim.clone(),
            if held_p {
                BookDelayMode::NeverReturn
            } else {
                BookDelayMode::Immediate
            },
        );
        // Simulate live SHM port with stale/missing SHM on flat leg (`try_read_fast_book` -> None).
        if held_p {
            h_port.has_fast_feed = true;
        } else {
            p_port.has_fast_feed = true;
        }
        let flat_calls = if held_p {
            h_port.fetch_calls.clone()
        } else {
            p_port.fetch_calls.clone()
        };
        let mut c =
            PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None)
                .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        held.set_book(book(T0 + 250, "100.00", "100.02"));
        let out = tokio::time::timeout(
            Duration::from_millis(100),
            c.step_live(&VirtualClock::new(T0 + 250), fx_one, |_| None),
        )
        .await
        .expect("must not wait for flat leg")
        .unwrap();
        assert!(matches!(out, PairStepOutcome::SingleLegReduced { .. }));
        assert!(held.position().is_zero());
        assert_eq!(
            flat_calls.load(Ordering::SeqCst),
            0,
            "stale SHM flat leg must issue ZERO async REST fetch_book calls"
        );
    }
}

#[tokio::test]
async fn r95_p1_1_preserves_200ms_boundary_invalid_open_leg_flag_priority_and_dual_open_safety() {
    // 1. Exact 200 ms reduces cleanly; 201 ms halts immediately with 0 orders even if open leg hangs.
    for (elapsed_ms, expect_halt, open_hangs) in [
        (200_u64, false, false),
        (201, true, false),
        (201, true, true),
    ] {
        let p_spec = mk_spec(VenueKind::Arcus, "SLA-USD");
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:SLA");
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone());
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_position(Decimal::new(1, 1));
        let p_port = ControlledBookPort::new(
            p_sim.clone(),
            if open_hangs {
                BookDelayMode::NeverReturn
            } else {
                BookDelayMode::Immediate
            },
        );
        let h_port = ControlledBookPort::new(h_sim.clone(), BookDelayMode::NeverReturn);
        let mut c =
            PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None)
                .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(book(T0 + 200 + elapsed_ms, "100.00", "100.02"));
        let out = tokio::time::timeout(
            Duration::from_millis(100),
            c.step_live(&VirtualClock::new(T0 + 200 + elapsed_ms), fx_one, |_| None),
        )
        .await
        .expect("must not hang")
        .unwrap();
        if expect_halt {
            assert!(
                matches!(out, PairStepOutcome::HaltedRisk { ref reason } if reason.contains("sla_breached"))
                    && c.is_halted()
                    && p_sim.submitted_orders().is_empty(),
                "elapsed={elapsed_ms} open_hangs={open_hangs}: {out:?}"
            );
        } else {
            assert!(
                matches!(out, PairStepOutcome::SingleLegReduced { filled, .. } if filled == Decimal::new(1, 1))
                    && !c.is_halted()
                    && p_sim.position().is_zero(),
                "elapsed={elapsed_ms}: {out:?}"
            );
        }
    }

    // 2. Open leg invalid/stale inside 200ms holds with 0 orders, then halts at 201ms.
    for held_p in [true, false] {
        let p_spec = mk_spec(VenueKind::Arcus, "INV-USD");
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:INV");
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone());
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        let held = if held_p { &p_sim } else { &h_sim };
        held.set_position(Decimal::new(1, 1));
        let p_port = ControlledBookPort::new(
            p_sim.clone(),
            if held_p {
                BookDelayMode::Immediate
            } else {
                BookDelayMode::NeverReturn
            },
        );
        let h_port = ControlledBookPort::new(
            h_sim.clone(),
            if held_p {
                BookDelayMode::NeverReturn
            } else {
                BookDelayMode::Immediate
            },
        );
        let mut c =
            PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None)
                .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        held.set_book(book(T0 - 6_000, "100.00", "100.02")); // stale open leg
        let inside = tokio::time::timeout(
            Duration::from_millis(100),
            c.step_live(&VirtualClock::new(T0 + 250), fx_one, |_| None),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(inside, PairStepOutcome::Hold { .. }) && !c.is_halted());
        assert!(held.submitted_orders().is_empty());
        let past = tokio::time::timeout(
            Duration::from_millis(100),
            c.step_live(&VirtualClock::new(T0 + 401), fx_one, |_| None),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(past, PairStepOutcome::HaltedRisk { .. }) && c.is_halted());
        assert!(held.submitted_orders().is_empty());
    }

    // 3. Flag priority: `pending_reconcile_verification` (429 after confirmed residual) MUST still
    // rescue immediately without awaiting flat leg; `pending_position_confirmation` (unconfirmed
    // read-1 glitch) MUST NOT rescue or falsely halt.
    let p_spec = mk_spec(VenueKind::Arcus, "FLAG-USD");
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:FLAG");
    let cfg = mk_cfg(p_spec.clone(), h_spec.clone());
    let p_sim = SimVenuePort::new(p_spec.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec.clone(), 500.0).unwrap();
    p_sim.set_position(Decimal::new(1, 1));
    let p_port = ControlledBookPort::new(p_sim.clone(), BookDelayMode::Immediate);
    let h_port = ControlledBookPort::new(h_sim.clone(), BookDelayMode::NeverReturn);
    let mut c_429 = PairBasisCoordinator::new(
        cfg.clone(),
        p_port.clone(),
        h_port,
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c_429.reconcile_from_venues(T0 + 200).await.unwrap();
    p_port.fail_account.store(true, Ordering::SeqCst);
    assert!(c_429.reconcile_from_venues(T0 + 220).await.is_err());
    assert!(c_429.has_pending_position_confirmation());
    assert!(c_429.confirmed_unplanned_residual_since_ms().is_some());
    p_sim.set_book(book(T0 + 250, "100.00", "100.02"));
    let out_429 = tokio::time::timeout(
        Duration::from_millis(100),
        c_429.step_live(&VirtualClock::new(T0 + 250), fx_one, |_| None),
    )
    .await
    .expect("pending_reconcile_verification must still rescue confirmed residual")
    .unwrap();
    assert!(matches!(out_429, PairStepOutcome::SingleLegReduced { .. }));
    assert!(p_sim.position().is_zero());

    // Unconfirmed read-1 glitch -> `pending_position_confirmation == true` -> 0 orders, no halt.
    let p_sim2 = SimVenuePort::new(p_spec, 500.0).unwrap();
    let h_sim2 = SimVenuePort::new(h_spec, 500.0).unwrap();
    let p_port2 = ControlledBookPort::new(p_sim2.clone(), BookDelayMode::Immediate);
    let h_port2 = ControlledBookPort::new(h_sim2.clone(), BookDelayMode::Immediate);
    p_port2.fail_confirm.store(true, Ordering::SeqCst);
    let mut c_unconf =
        PairBasisCoordinator::new(cfg, p_port2, h_port2, 1_000.0, utc_day_from_ms(T0), None)
            .unwrap();
    p_sim2.set_position(Decimal::new(1, 1));
    assert!(c_unconf.reconcile_from_venues(T0 + 200).await.is_err());
    assert!(c_unconf.confirmed_unplanned_residual_since_ms().is_none());
    p_sim2.set_book(book(T0 + 500, "100.00", "100.02"));
    h_sim2.set_book(book(T0 + 500, "100.00", "100.02"));
    let out_u = c_unconf
        .step_live(&VirtualClock::new(T0 + 500), fx_one, |_| None)
        .await
        .unwrap();
    assert!(
        !c_unconf.is_halted(),
        "unconfirmed glitch must not halt: {out_u:?}"
    );
    assert!(p_sim2.submitted_orders().is_empty());

    // 4. Cross-stablecoin Primary rescue with hung flat leg and non-1.0 FX scales native limit accurately.
    let p_fx_spec = mk_spec(VenueKind::Arcus, "FX-USD");
    let h_fx_spec = mk_spec(VenueKind::TradeXyz, "xyz:FX");
    let cfg_fx = mk_cfg(p_fx_spec.clone(), h_fx_spec.clone());
    let p_fx = SimVenuePort::new(p_fx_spec, 500.0).unwrap();
    let h_fx = SimVenuePort::new(h_fx_spec, 500.0).unwrap();
    p_fx.set_position(Decimal::new(1, 1));
    let mut c_fx = PairBasisCoordinator::new(
        cfg_fx,
        ControlledBookPort::new(p_fx.clone(), BookDelayMode::Immediate),
        ControlledBookPort::new(h_fx, BookDelayMode::NeverReturn),
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c_fx.reconcile_from_venues(T0 + 200).await.unwrap();
    p_fx.set_book(book(T0 + 250, "100.00", "100.02"));
    let out_fx = tokio::time::timeout(
        Duration::from_millis(100),
        c_fx.step_live(
            &VirtualClock::new(T0 + 250),
            |_, _, ts| Some(FxQuote::new(1.002, 1.0, ts)),
            |_| None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(out_fx, PairStepOutcome::SingleLegReduced { .. }));
    assert!(p_fx.position().is_zero());
    let px = p_fx.submitted_orders()[0].limit_price;
    assert!(px > Decimal::from(99) && px <= Decimal::from(100));

    // 5. Carbon P1-4: corrupt/extreme FX or scale_book_prices error during single-leg Primary
    // rescue MUST degrade to 1:1 inside 200 ms AND latch HaltedRisk when crossing 200 ms SLA.
    for corrupt_fx in [
        FxQuote::new(0.0, 1.0, T0 + 250),
        FxQuote::new(f64::NAN, 1.0, T0 + 250),
        FxQuote::new(1e308, 1e-308, T0 + 250),
    ] {
        let p_c = SimVenuePort::new(mk_spec(VenueKind::Arcus, "CFX-USD"), 500.0).unwrap();
        let h_c = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:CFX"), 500.0).unwrap();
        p_c.set_position(Decimal::new(1, 1));
        let mut c_c = PairBasisCoordinator::new(
            mk_cfg(p_c.spec().clone(), h_c.spec().clone()),
            ControlledBookPort::new(p_c.clone(), BookDelayMode::Immediate),
            ControlledBookPort::new(h_c, BookDelayMode::NeverReturn),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c_c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_c.set_book(book(T0 + 250, "100.00", "100.02"));
        let out_c = c_c
            .step_live(
                &VirtualClock::new(T0 + 250),
                |_, _, _| Some(corrupt_fx),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(
                out_c,
                PairStepOutcome::SingleLegReduced {
                    leg: LegRole::Primary,
                    ..
                }
            ),
            "corrupt FX must degrade to 1:1 and rescue Primary: {out_c:?}"
        );
        assert!(p_c.position().is_zero());
    }

    // Crossing the 200 ms ADL SLA during Primary fetch with corrupt FX + invalid scaled book MUST
    // latch `self.halted = true` and return `HaltedRisk` instead of aborting with `Err`.
    let p_sla = SimVenuePort::new(mk_spec(VenueKind::Arcus, "CFXSLA-USD"), 500.0).unwrap();
    let h_sla = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:CFXSLA"), 500.0).unwrap();
    p_sla.set_position(Decimal::new(1, 1));
    let mut c_sla = PairBasisCoordinator::new(
        mk_cfg(p_sla.spec().clone(), h_sla.spec().clone()),
        ControlledBookPort::new(p_sla.clone(), BookDelayMode::SleepMs(60)),
        ControlledBookPort::new(h_sla, BookDelayMode::NeverReturn),
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c_sla.reconcile_from_venues(T0 + 200).await.unwrap();
    let clk_sla = VirtualClock::new(T0 + 350); // fetch_ms = +150ms (inside 200ms)
    let clk_bump = clk_sla.clone();
    // Invalid crossed book would make `scale_book_prices` Err if called before ADL SLA check.
    let mut bad_p = book(T0 + 350, "100.00", "100.02");
    bad_p.bid_px = Decimal::from(105);
    p_sla.set_book(bad_p);
    let bump_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        clk_bump.set_ms(T0 + 410); // +210ms > 200ms SLA before fetch_book (60ms) returns
    });
    let out_sla = c_sla
        .step_live(
            &clk_sla,
            |_, _, ts| Some(FxQuote::new(1.002, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    bump_task.await.unwrap();
    assert!(
        matches!(out_sla, PairStepOutcome::HaltedRisk { ref reason } if reason.contains("sla_breached")),
        "breached ADL SLA in rescue_single_leg_primary must halt fail-closed: {out_sla:?}"
    );
    assert!(c_sla.is_halted());
}

#[tokio::test]
async fn r10_p0_material_breach_arms_sla_on_first_tick_book_error_stale_book_and_corrupt_fx() {
    let mut p_spec = mk_spec(VenueKind::Arcus, "R10-USD");
    let mut h_spec = mk_spec(VenueKind::TradeXyz, "xyz:R10");
    p_spec.step_size = Decimal::new(1, 2);
    p_spec.min_order_size = Decimal::new(1, 2);
    p_spec.min_order_notional_usd = 5.0;
    h_spec.step_size = Decimal::new(1, 2);
    h_spec.min_order_size = Decimal::new(1, 2);
    h_spec.min_order_notional_usd = 10.0;
    let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone());
    cfg.max_order_usd = 50.0;
    cfg.max_notional_usd = 100.0;
    cfg.max_total_notional_usd = 100.0;

    // Seed (-0.11, +0.20) (45% naked delta, $9 < $10 partial trim impossible) AFTER a healthy BBO
    // tick has populated last_primary_bbo/last_hedge_bbo so has_active_adl_delta_breach() == false.
    let seed_coord = |p_mode: BookDelayMode, h_mode: BookDelayMode| {
        let p_sim = SimVenuePort::new(p_spec.clone(), 5_000.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec.clone(), 5_000.0).unwrap();
        p_sim.set_book(book(T0 + 100, "100.00", "100.02"));
        h_sim.set_book(book(T0 + 100, "100.00", "100.02"));
        let c = PairBasisCoordinator::new(
            cfg.clone(),
            ControlledBookPort::new(p_sim.clone(), p_mode),
            ControlledBookPort::new(h_sim.clone(), h_mode),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        (p_sim, h_sim, c)
    };

    // 1. First tick after breach hits book fetch error -> arms SLA immediately and halts >200ms.
    let (p1, h1, mut c1) = seed_coord(BookDelayMode::Immediate, BookDelayMode::Immediate);
    c1.reconcile_from_venues(T0 + 50).await.unwrap();
    let _ = c1
        .step_live(&VirtualClock::new(T0 + 100), fx_one, |_| None)
        .await
        .unwrap();
    p1.set_position(Decimal::new(-11, 2));
    h1.set_position(Decimal::new(20, 2));
    c1.reconcile_from_venues(T0 + 200).await.unwrap();
    assert!(c1.confirmed_unplanned_residual_since_ms().is_none());
    p1.clear_book();
    let out1 = c1
        .step_live(&VirtualClock::new(T0 + 300), fx_one, |_| None)
        .await
        .unwrap();
    assert!(matches!(out1, PairStepOutcome::Hold { .. }));
    assert_eq!(c1.confirmed_unplanned_residual_since_ms(), Some(T0 + 300));
    let out1b = c1
        .step_live(&VirtualClock::new(T0 + 501), fx_one, |_| None)
        .await
        .unwrap();
    assert!(matches!(out1b, PairStepOutcome::HaltedRisk { .. }));

    // 2. First tick after breach hits stale book -> arms SLA immediately and halts >200ms.
    let (p2, h2, mut c2) = seed_coord(BookDelayMode::Immediate, BookDelayMode::Immediate);
    c2.reconcile_from_venues(T0 + 50).await.unwrap();
    let _ = c2
        .step_live(&VirtualClock::new(T0 + 100), fx_one, |_| None)
        .await
        .unwrap();
    p2.set_position(Decimal::new(-11, 2));
    h2.set_position(Decimal::new(20, 2));
    c2.reconcile_from_venues(T0 + 200).await.unwrap();
    p2.set_book(book(T0, "100.00", "100.02"));
    h2.set_book(book(T0 + 300, "100.00", "100.02"));
    assert!(matches!(
        c2.step_live(&VirtualClock::new(T0 + 6_000), fx_one, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::Hold { .. }
    ));
    assert_eq!(c2.confirmed_unplanned_residual_since_ms(), Some(T0 + 6_000));
    assert!(matches!(
        c2.step_live(&VirtualClock::new(T0 + 6_201), fx_one, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::HaltedRisk { .. }
    ));

    // 3. First tick after breach hits scale_book_prices overflow -> corrupt_fx_fallback degrades
    // to 1:1, arms SLA immediately, and halts past 200ms SLA.
    let mut p3_spec = p_spec.clone();
    let mut h3_spec = h_spec.clone();
    p3_spec.settlement_currency = Some("USD1".to_owned());
    h3_spec.settlement_currency = Some("USDC".to_owned());
    let mut cfg3 = mk_cfg(p3_spec.clone(), h3_spec.clone());
    cfg3.max_order_usd = 50.0;
    cfg3.max_notional_usd = 100.0;
    cfg3.max_total_notional_usd = 100.0;
    let p3 = SimVenuePort::new(p3_spec, 5_000.0).unwrap();
    let h3 = SimVenuePort::new(h3_spec, 5_000.0).unwrap();
    p3.set_book(book(T0 + 100, "100.00", "100.02"));
    h3.set_book(book(T0 + 100, "100.00", "100.02"));
    let mut c3 = PairBasisCoordinator::new(
        cfg3,
        ControlledBookPort::new(p3.clone(), BookDelayMode::Immediate),
        ControlledBookPort::new(h3.clone(), BookDelayMode::Immediate),
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    assert!(c3.audit().requires_cross_stablecoin_peg);
    c3.reconcile_from_venues(T0 + 50).await.unwrap();
    let _ = c3
        .step_live(&VirtualClock::new(T0 + 100), fx_one, |_| None)
        .await
        .unwrap();
    p3.set_position(Decimal::new(-11, 2));
    h3.set_position(Decimal::new(20, 2));
    c3.reconcile_from_venues(T0 + 200).await.unwrap();
    let mk_overflow_p = |ts: u64| {
        NormalizedLegBook::from_l1(
            ts,
            ts,
            Decimal::MAX - Decimal::ONE,
            Decimal::from(10),
            Decimal::MAX,
            Decimal::from(10),
        )
        .unwrap()
    };
    let mk_thin_h = |ts: u64| {
        NormalizedLegBook::from_l1(
            ts,
            ts,
            "100.00".parse().unwrap(),
            Decimal::new(1, 2),
            "100.02".parse().unwrap(),
            Decimal::new(1, 2),
        )
        .unwrap()
    };
    p3.set_book(mk_overflow_p(T0 + 300));
    h3.set_book(mk_thin_h(T0 + 300));
    let scale_fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.001, 1.0, ts));
    assert!(matches!(
        c3.step_live(&VirtualClock::new(T0 + 300), scale_fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::Hold { .. }
    ));
    assert_eq!(c3.confirmed_unplanned_residual_since_ms(), Some(T0 + 300));
    p3.set_book(mk_overflow_p(T0 + 501));
    h3.set_book(mk_thin_h(T0 + 501));
    assert!(matches!(
        c3.step_live(&VirtualClock::new(T0 + 501), scale_fx, |_| None)
            .await
            .unwrap(),
        PairStepOutcome::HaltedRisk { .. }
    ));
}
