use super::*;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
#[cfg(feature = "legacy-routes")]
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;
use std::str::FromStr;

#[path = "pair_basis_passive_receipt_tests.rs"]
mod receipts;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).expect("decimal")
}

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    let mut s = crate::strategy::pair_basis::test_support::test_spec(venue, market);
    s.tier = "growth".into();
    s.settlement_currency = Some("USDC".into());
    s.step_size = d("0.01");
    s.min_order_size = d("0.01");
    s.min_order_notional_usd = 10.0;
    s
}

fn mk_book(ts_ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    crate::strategy::pair_basis::test_support::test_book_sz(ts_ms, bid, "10", ask, "10")
}

#[tokio::test]
async fn passive_wait_throttles_rest_polling_and_advances_live_clock() {
    let p = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
    let h = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
    let t0 = 1_797_300_000_000_u64;
    h.set_book(mk_book(t0, "99.98", "100.00"));
    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    let req = VenueOrderReq {
        client_order_id: "po-throttle".into(),
        is_buy: false,
        qty: d("0.20"),
        limit_price: d("100.01"),
        tif: OrderTimeInForce::PostOnly,
        reduce_only: true,
    };
    let initial = p.submit_order(&req).await.unwrap();
    assert_eq!(initial.status, VenueOrderStatus::Resting);

    // Over a 100 ms wait without private WS, async terminal lookup must fire at most ONCE
    // during the wait loop (+1 post-cancel verification = <= 2 total), never 5+ (20 ms storm).
    let res = supervise_resting_passive_leg1(
        &p,
        &h,
        initial,
        &req,
        LegRole::Primary,
        Decimal::ONE,
        100,
        0.0,
        0.5,
        t0,
    )
    .await
    .unwrap();
    assert_eq!(res.status, VenueOrderStatus::Rejected);
    assert_eq!(p.cancel_calls(), 1);
    assert!(
        p.terminal_queries() <= 2,
        "expected <= 2 throttled terminal queries (1 wait + 1 post-cancel), got {}",
        p.terminal_queries()
    );
    assert!(
        h.book_queries() <= 1,
        "expected <= 1 throttled REST book query during 100 ms wait, got {}",
        h.book_queries()
    );
}

#[tokio::test]
async fn passive_wait_cancels_fail_closed_when_fast_book_goes_stale_with_advancing_clock() {
    let p = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
    let h = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
    let t0 = 1_797_300_000_000_u64;
    h.set_book(mk_book(t0, "99.98", "100.00"));
    h.set_fast_book_max_age_ms(Some(35)); // SHM expires after 35 ms if receipt_ms stays at t0
    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    let req = VenueOrderReq {
        client_order_id: "po-stale".into(),
        is_buy: false,
        qty: d("0.20"),
        limit_price: d("100.01"),
        tif: OrderTimeInForce::PostOnly,
        reduce_only: true,
    };
    let initial = p.submit_order(&req).await.unwrap();

    let started = Instant::now();
    let res = supervise_resting_passive_leg1(
        &p,
        &h,
        initial,
        &req,
        LegRole::Primary,
        Decimal::ONE,
        500,
        0.0,
        0.5,
        t0,
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(res.status, VenueOrderStatus::Rejected);
    assert_eq!(p.cancel_calls(), 1);
    assert_eq!(
        h.book_queries(),
        0,
        "stale SHM must fail-closed without hammering HTTP fetch_book"
    );
    assert!(
        h.last_book_now_ms().unwrap_or(0) > t0,
        "supervision clock must advance beyond entry t0"
    );
    assert!(
        elapsed < Duration::from_millis(300),
        "stale SHM should cancel early instead of waiting full 500 ms (took {:?})",
        elapsed
    );
}

struct DelayedPort<'a> {
    sim: &'a SimVenuePort,
    terminal_delay: Duration,
    book_delay: Duration,
    cancel_times: std::sync::Mutex<Vec<tokio::time::Instant>>,
    fast_terminal: Option<(tokio::time::Instant, VenueOrderResult)>,
}

impl<'a> DelayedPort<'a> {
    fn new(sim: &'a SimVenuePort) -> Self {
        Self {
            sim,
            terminal_delay: Duration::ZERO,
            book_delay: Duration::ZERO,
            cancel_times: std::sync::Mutex::new(Vec::new()),
            fast_terminal: None,
        }
    }
}

#[async_trait::async_trait]
impl VenuePort for DelayedPort<'_> {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        tokio::time::sleep(self.book_delay).await;
        self.sim.fetch_book(now_ms).await
    }

    async fn fetch_account(
        &self,
        now_ms: u64,
    ) -> Result<crate::runtime::venue_port::VenueAccountState> {
        self.sim.fetch_account(now_ms).await
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.sim.submit_order(req).await
    }

    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }

    fn has_fast_book_feed(&self) -> bool {
        self.sim.has_fast_book_feed()
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.sim.try_read_fast_book(now_ms)
    }

    fn has_fast_terminal_feed(&self) -> bool {
        self.fast_terminal.is_some()
    }

    fn try_poll_order_terminal_fast(
        &self,
        _client_order_id: &str,
        _exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        self.fast_terminal
            .as_ref()
            .filter(|(at, _)| tokio::time::Instant::now() >= *at)
            .map(|(_, result)| result.clone())
    }

    async fn cancel_order(&self, cid: &str, oid: Option<&str>) -> Result<()> {
        self.cancel_times
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
        self.sim.cancel_order(cid, oid).await
    }

    async fn query_order_terminal(
        &self,
        cid: &str,
        oid: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        let pending = self.cancel_times.lock().unwrap().is_empty();
        if pending {
            tokio::time::sleep(self.terminal_delay).await;
        }
        self.sim.query_order_terminal(cid, oid).await
    }
}

fn supervised_request() -> VenueOrderReq {
    VenueOrderReq {
        client_order_id: "synthetic-supervisor".into(),
        is_buy: false,
        qty: d("0.20"),
        limit_price: d("100.01"),
        tif: OrderTimeInForce::PostOnly,
        reduce_only: true,
    }
}

async fn run_delayed_supervisor(
    p: &DelayedPort<'_>,
    h: &DelayedPort<'_>,
    now_ms: u64,
    wait_ms: u64,
) -> VenueOrderResult {
    p.sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    let req = supervised_request();
    let initial = p.submit_order(&req).await.unwrap();
    assert_eq!(initial.status, VenueOrderStatus::Resting);
    supervise_resting_passive_leg1(
        p,
        h,
        initial,
        &req,
        LegRole::Primary,
        Decimal::ONE,
        wait_ms,
        0.0,
        0.5,
        now_ms,
    )
    .await
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn passive_supervisor_slow_terminal_cannot_hide_expiring_fast_hedge_book() {
    let primary = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
    let hedge = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
    let now_ms = 1_797_300_000_000_u64;
    hedge.set_book(mk_book(now_ms, "99.98", "100.00"));
    hedge.set_fast_book_max_age_ms(Some(35));
    let mut p = DelayedPort::new(&primary);
    p.terminal_delay = Duration::from_millis(450);
    let h = DelayedPort::new(&hedge);
    let start = tokio::time::Instant::now();

    let result = run_delayed_supervisor(&p, &h, now_ms, 120).await;

    assert_eq!(result.status, VenueOrderStatus::Rejected);
    let cancellations = p.cancel_times.lock().unwrap();
    assert_eq!(cancellations.len(), 1);
    assert_eq!(cancellations[0] - start, Duration::from_millis(40));
    assert_eq!(primary.terminal_queries(), 1);
    assert_eq!(hedge.book_queries(), 0);
}

#[tokio::test(start_paused = true)]
async fn passive_supervisor_slow_rest_book_cannot_slip_the_wait_deadline() {
    let primary = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
    let hedge = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
    let now_ms = 1_797_300_000_000_u64;
    hedge.set_book(mk_book(now_ms, "99.98", "100.00"));
    let p = DelayedPort::new(&primary);
    let mut h = DelayedPort::new(&hedge);
    h.book_delay = Duration::from_millis(500);
    let start = tokio::time::Instant::now();

    let result = run_delayed_supervisor(&p, &h, now_ms, 100).await;

    assert_eq!(result.status, VenueOrderStatus::Rejected);
    let cancellations = p.cancel_times.lock().unwrap();
    assert_eq!(cancellations.len(), 1);
    assert_eq!(cancellations[0] - start, Duration::from_millis(100));
    assert_eq!(hedge.book_queries(), 0);
}

#[tokio::test(start_paused = true)]
async fn passive_supervisor_observes_fast_terminal_while_rest_book_is_in_flight() {
    let primary = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
    let hedge = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
    let now_ms = 1_797_300_000_000_u64;
    hedge.set_book(mk_book(now_ms, "99.98", "100.00"));
    let mut p = DelayedPort::new(&primary);
    let mut h = DelayedPort::new(&hedge);
    h.book_delay = Duration::from_millis(500);
    let start = tokio::time::Instant::now();
    let order = supervised_request();
    let terminal = VenueOrderResult {
        client_order_id: order.client_order_id,
        exchange_order_id: Some(format!("sim-rest-{}-1", primary.spec().venue)),
        status: VenueOrderStatus::Filled,
        filled_qty: order.qty,
        avg_fill_price: Some(order.limit_price),
        reason: None,
    };
    p.fast_terminal = Some((start + Duration::from_millis(60), terminal.clone()));

    let result = run_delayed_supervisor(&p, &h, now_ms, 120).await;

    assert_eq!(result, terminal);
    assert_eq!(
        tokio::time::Instant::now() - start,
        Duration::from_millis(60)
    );
    assert!(p.cancel_times.lock().unwrap().is_empty());
    assert_eq!(primary.terminal_queries(), 0);
    assert_eq!(hedge.book_queries(), 0);
}

#[tokio::test(start_paused = true)]
async fn passive_supervision_quiet_wait_past_jump_window_still_catches_flash_jump() {
    use crate::daily_loss::utc_day_from_ms;
    use crate::runtime::pair_basis_portfolio::PairPortfolioConfig;
    use crate::strategy::basis_core::BasisToxicityGuardConfig;
    use crate::strategy::pair_basis::{FxQuote, PairStepOutcome};
    use aleph_domain::VirtualClock;

    let example: PairPortfolioConfig = toml::from_str(include_str!(
        "../../config.pair_basis.multivenue_portfolio.example.toml"
    ))
    .unwrap();
    let (mut cfg, _) = example
        .expand_and_validate()
        .unwrap()
        .into_iter()
        .find(|(c, _)| c.pair_id == "arcus_xyz_rklb")
        .unwrap();
    cfg.dry_run = false;
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.passive_exit_wait_ms = 3_500;
    cfg.passive_exit_ioc_bypass_edge_bp = Some(5.0);
    cfg.persist_ms = 0;
    cfg.post_trade_refresh_lock = false;
    cfg.max_notional_usd = 60.0;
    cfg.max_total_notional_usd = 60.0;
    cfg.max_order_usd = 50.0;
    cfg.toxicity_guard = BasisToxicityGuardConfig {
        enabled: true,
        jump_window_ms: 1_000,
        max_hedge_abs_move_bps: 50.0,
        ..Default::default()
    };

    let t0 = 1_797_300_000_000_u64;
    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    h.set_fast_book_max_age_ms(Some(5_000));
    p.set_fast_terminal_push(true);
    let mut c = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1_000.0,
        utc_day_from_ms(t0),
        None,
    )
    .unwrap();
    p.set_position(d("0.20"));
    h.set_position(d("-0.20"));
    c.reconcile_from_venues(t0 + 250).await.unwrap();

    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    p.set_book(mk_book(t0 + 400, "100.03", "100.05"));
    h.set_book(mk_book(t0 + 400, "100.00", "100.02"));

    // Spawn a virtual-time task that keeps Hedge quiet past `jump_window_ms = 1_000` (1_100 ms),
    // then flashes Hedge +1,000 bps at t0 + 1_600 so passive supervision fast-cancels Primary.
    let h_jump = h.clone();
    let jump_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        h_jump.set_book(mk_book(t0 + 1_600, "110.00", "110.02"));
    });

    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let step1 = c
        .step_live(&VirtualClock::new(t0 + 500), fx, |_| None)
        .await
        .unwrap();
    jump_task.await.unwrap();
    assert_eq!(
        p.cancel_calls(),
        1,
        "expected fast cancel on flash jump: {step1:?}"
    );
    assert_eq!(p.position(), d("0.20"));

    // 20 ms after the +1,000 bps jump, Primary lags while Hedge is at 110.01: MUST block on jump guard!
    p.set_book(mk_book(t0 + 1_620, "100.03", "100.05"));
    h.set_book(mk_book(t0 + 1_620, "110.00", "110.02"));
    let pre = p.submitted_orders().len() + h.submitted_orders().len();
    let step2 = c
        .step_live(&VirtualClock::new(t0 + 1_620), fx, |_| None)
        .await
        .unwrap();
    assert_eq!(
        step2,
        PairStepOutcome::Hold {
            reason: "toxicity_hedge_jump_velocity".to_owned()
        },
        "quiet passive wait past jump_window_ms blinded toxicity_hedge_jump_velocity: {step2:?}"
    );
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), pre);
}

#[tokio::test]
async fn passive_supervision_cancel_race_pins_unaccepted_supervised_second_leg_and_constrains_valuation()
 {
    use crate::daily_loss::utc_day_from_ms;
    use crate::runtime::pair_basis_portfolio::PairPortfolioConfig;
    use crate::strategy::pair_basis::{FxQuote, PairStepOutcome};
    use aleph_domain::VirtualClock;

    let t0 = 1_797_300_000_000_u64;
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let example: PairPortfolioConfig = toml::from_str(include_str!(
        "../../config.pair_basis.multivenue_portfolio.example.toml"
    ))
    .unwrap();
    let base_rklb = || {
        let (mut cfg, _) = example
            .expand_and_validate()
            .unwrap()
            .into_iter()
            .find(|(c, _)| c.pair_id == "arcus_xyz_rklb")
            .unwrap();
        cfg.dry_run = false;
        cfg
    };

    // Part A: `first_leg = Hedge`, `second_leg = Primary` — un-accepted supervised `P_B`
    // (`TimeRegressed` OR future-skewed `InvalidBook`) fast-cancels Hedge, Hedge cancel-race fills,
    // Primary Leg-2 IOC fills -> `P_B` MUST be pinned so re-polling cannot bypass refresh lock.
    for kind in ["time_regressed", "future_source"] {
        let cfg = base_rklb();
        let skew_ms = cfg.max_venue_clock_skew_ms;
        let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        let mut c = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        p.set_position(d("0.15"));
        h.set_position(d("-0.15"));
        c.reconcile_from_venues(t0 + 250).await.unwrap();
        p.set_fast_book_max_age_ms(Some(5_000));
        h.set_fast_terminal_push(true);
        h.set_tick_size(d("0.01"));
        h.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ONE,
        });
        p.set_book(mk_book(t0 + 400, "100.03", "100.05"));
        h.set_book(mk_book(t0 + 400, "100.00", "100.02"));
        let mut pb = mk_book(
            if kind == "time_regressed" {
                t0 + 390
            } else {
                t0 + 490
            },
            "99.96",
            "99.98",
        );
        pb.source_ms = if kind == "time_regressed" {
            t0 + 490
        } else {
            t0 + 500 + skew_ms + 100
        };
        if kind == "future_source" {
            assert_eq!(
                c.core().config().primary_book_problem(t0 + 500, &pb),
                Some("invalid_primary_source_time"),
                "future_source probe must strictly exceed max_venue_clock_skew_ms at observe time"
            );
        }
        let exit = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    if !h.submitted_orders().is_empty() {
                        p.set_book(pb.clone());
                    }
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            exit,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ));
        assert!(p.position().is_zero() && h.position().is_zero());

        // Re-polling pre-fill `pb` once wall clock reaches t0 + 800..1_050 MUST NOT re-enter!
        let pre = p.submitted_orders().len() + h.submitted_orders().len();
        for dt in [800_u64, 1_050] {
            let mut repoll = pb.clone();
            repoll.receipt_ms = t0 + dt;
            if kind == "future_source" {
                assert_eq!(
                    c.core().config().primary_book_problem(t0 + dt, &repoll),
                    None,
                    "repoll at dt={dt} must be within skew bounds so pin promotion is exercised"
                );
            }
            p.set_book(repoll);
            h.set_book(mk_book(t0 + dt, "100.12", "100.14"));
            let out = c
                .step_live(&VirtualClock::new(t0 + dt), fx, |_| None)
                .await
                .unwrap();
            assert_eq!(
                out,
                PairStepOutcome::Hold {
                    reason: "awaiting_post_trade_refresh".to_owned()
                },
                "kind={kind} dt={dt}: un-accepted supervised P_B bypassed refresh lock: {out:?}"
            );
        }
        assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), pre);
    }

    // Part B: `first_leg = Primary`, `second_leg = Hedge`, partial exit (+0.4/-0.4, 0.2 clip) —
    // future-receipt `InvalidBook` OR source-/receipt-regressed `TimeRegressed` supervised `H_B`
    // fast-cancels Primary, Primary cancel-race fills 0.2, Hedge Leg-2 IOC fills 0.2 at 100.72 ->
    // MUST floor valuation & mark valid_window fail-closed (Carbon P1-1 Traces A & B).
    for kind in ["future_rx_invalid", "source_regressed", "receipt_regressed"] {
        let mut cfg = base_rklb();
        cfg.first_leg_override = Some(LegRole::Primary);
        cfg.max_notional_usd = 60.0;
        cfg.max_total_notional_usd = 60.0;
        cfg.max_order_usd = 20.5;
        cfg.slippage_bps = 90.0;
        cfg.orphan_unwind_slippage_bps = 100.0;
        cfg.passive_exit_wait_ms = 500;
        cfg.passive_exit_ioc_bypass_edge_bp = Some(5.0);
        let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        let mut c = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        p.set_position(d("0.40"));
        h.set_position(d("-0.40"));
        c.reconcile_from_venues(t0 + 250).await.unwrap();
        h.set_fast_book_max_age_ms(Some(5_000));
        p.set_fast_terminal_push(true);
        p.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ONE,
        });
        let mut pa = mk_book(t0 + 400, "100.03", "100.05");
        pa.bid_sz = d("0.20");
        pa.bids[0].1 = pa.bid_sz;
        let mut ha = mk_book(t0 + 400, "100.00", "100.02");
        ha.source_ms = if kind == "source_regressed" {
            t0 + 500
        } else {
            t0 + 300
        };
        p.set_book(pa);
        h.set_book(ha);
        let mut hb = match kind {
            "future_rx_invalid" => {
                let mut b = mk_book(t0 + 9_900, "100.70", "100.72");
                b.source_ms = t0 + 450;
                b
            }
            "source_regressed" => {
                let mut b = mk_book(t0 + 500, "100.70", "100.72");
                b.source_ms = t0 + 480;
                b
            }
            _ => {
                let mut b = mk_book(t0 + 390, "100.70", "100.72");
                b.source_ms = t0 + 450;
                b
            }
        };
        let exit = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    if !p.submitted_orders().is_empty() {
                        h.set_book(hb.clone());
                    }
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            exit,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ));
        assert_eq!(p.position(), d("0.20"));
        assert!(
            c.open_notional_usd() >= 0.20 * 100.72 - 1e-6,
            "kind={kind}: expected floor >= 20.144, got {}",
            c.open_notional_usd()
        );
        assert!(
            c.open_valuation_valid_window().is_none(),
            "kind={kind}: un-accepted supervised Hedge cancel-race fill must leave valid_window fail-closed"
        );
        // Pre-fill cached Fresh frame (rx=t0+460 < post_fill=t0+500) must NOT downgrade or heal.
        hb.source_ms = t0 + 520;
        hb.receipt_ms = t0 + 460;
        hb.bid_px = d("100.00");
        hb.ask_px = d("100.02");
        hb.bids[0].0 = hb.bid_px;
        hb.asks[0].0 = hb.ask_px;
        p.set_book(mk_book(t0 + 600, "100.00", "100.02"));
        h.set_book(hb);
        let _ = c
            .step_live(&VirtualClock::new(t0 + 600), fx, |_| None)
            .await
            .unwrap();
        assert!(
            c.open_notional_usd() >= 0.20 * 100.72 - 1e-6,
            "kind={kind}: pre-fill cached Fresh frame downgraded valuation to {}",
            c.open_notional_usd()
        );
        assert!(
            c.open_valuation_valid_window().is_none(),
            "kind={kind}: pre-fill cached Fresh frame prematurely healed valid_window"
        );
    }

    // Part C: Consecutive advancing future-skewed InvalidBook fills across two timed-out partial
    // exits (bk1 then strictly advancing bk2 while still unverified) MUST promote
    // unverified_pinned_source to bk2 and heal cleanly when bk2 is re-polled (Carbon P1-3).
    let mut cfg = base_rklb();
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.max_notional_usd = 60.0;
    cfg.max_total_notional_usd = 60.0;
    cfg.max_order_usd = 20.5;
    cfg.slippage_bps = 90.0;
    cfg.orphan_unwind_slippage_bps = 100.0;
    cfg.exit_taper_start_ms = Some(60_000);
    cfg.max_hold_ms = 120_000;
    cfg.passive_exit_wait_ms = 0;
    let skew_ms = cfg.max_venue_clock_skew_ms;
    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut c = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1_000.0,
        utc_day_from_ms(t0),
        None,
    )
    .unwrap();
    p.set_position(d("0.60"));
    h.set_position(d("-0.60"));
    c.reconcile_from_venues(t0 + 250).await.unwrap();

    let t1 = t0 + 120_400;
    let mut bk1 = mk_book(t1 + 80, "100.70", "100.72");
    bk1.source_ms = t1 + 100 + skew_ms + 100;
    let mut bk2 = mk_book(t1 + 140, "101.00", "101.02");
    bk2.source_ms = bk1.source_ms + 50;
    for (step_ms, ha_rx, unwind_bk) in [(t1 + 100, t1, &bk1), (t1 + 150, t1 + 120, &bk2)] {
        h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
        h.push_outcome(SimOrderOutcome::FillFull);
        let mut pa = mk_book(ha_rx, "100.03", "100.05");
        pa.bid_sz = d("0.20");
        pa.bids[0].1 = pa.bid_sz;
        let mut ha = mk_book(ha_rx, "100.00", "100.02");
        ha.source_ms = t1;
        p.set_book(pa);
        h.set_book(ha);
        let exit = c
            .step_live(
                &VirtualClock::new(step_ms),
                |_, _, ts| {
                    h.set_book(unwind_bk.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(
                exit,
                PairStepOutcome::PairedExecuted {
                    kind: "exit",
                    orphan_unwound,
                    residual,
                    ..
                } if orphan_unwound > Decimal::ZERO && residual.is_zero()
            ),
            "step_ms={step_ms}: expected unwind exit, got {exit:?}"
        );
        assert!(c.open_valuation_valid_window().is_none());
    }
    assert_eq!(p.position(), d("0.20"));
    assert!(c.open_notional_usd() >= 0.20 * 101.02 - 1e-6);

    let t_heal = bk2.source_ms - skew_ms;
    let mut pa_heal = mk_book(t_heal, "101.00", "101.02");
    pa_heal.bid_sz = d("0.01");
    pa_heal.bids[0].1 = pa_heal.bid_sz;
    let mut bk2_repoll = bk2;
    bk2_repoll.receipt_ms = t_heal;
    p.set_book(pa_heal);
    h.set_book(bk2_repoll);
    let _ = c
        .step_live(&VirtualClock::new(t_heal), fx, |_| None)
        .await
        .unwrap();
    assert_eq!(p.position(), d("0.20"));
    assert!(
        matches!(c.open_valuation_valid_window(), Some((_, hi)) if hi < u64::MAX),
        "re-polling final advancing fill pin bk2 must heal non-flat unverified valuation"
    );
    assert!((c.open_notional_usd() - 0.20 * 101.01).abs() < 1e-6);
}

#[cfg(feature = "legacy-routes")]
#[test]
fn s2_p2_2_sell_side_passive_price_matches_net_edge_denominator_at_zero_cancel_floor() {
    let first = mk_book(1_797_300_000_000, "99.90", "100.20");
    let second = mk_book(1_797_300_000_000, "99.98", "100.00");
    let px =
        compute_passive_post_only_price(false, &first, second.ask_px, Some(d("0.001")), true, 10.0);
    assert_eq!(px, d("100.101"));
    let edge = passive_leg1_net_edge_bps(false, px, &second, 0.0).unwrap();
    assert!(
        edge >= 10.0,
        "sell passive price {px} must satisfy >=10.0bp net edge at zero cancel floor, got {edge}"
    );
}
