//! Serial execution, external inventory changes, and the first safe reconciliation checkpoint.
//! Synthetic venue orders only. Never use the live clock to assert a precise latency.
use super::*;
use crate::runtime::venue_port::OrderTimeInForce;

const B: usize = 14;
const SIZE: &str = "0.15";

#[derive(Default, Debug)]
struct Events {
    first: Option<Instant>,
    first_slot: Option<usize>,
    first_attempts: usize,
    next_slot: Option<usize>,
    cancel: Option<Instant>,
    second: Option<Instant>,
    discovered: Option<Instant>,
    confirmed: Option<Instant>,
    reduce: Option<Instant>,
}

struct LoopLeg {
    sim: SimVenuePort,
    idx: usize,
    is_primary: bool,
    events: Arc<Mutex<Events>>,
    b_hedge: SimVenuePort,
    shutdown: ShutdownLatch,
    inject: bool,
    stale: bool,
}

#[async_trait]
impl VenuePort for LoopLeg {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        // A visit can end at the post-WAL deadline without a wire order.
        if self.is_primary && self.idx < 2 && !self.inject && !self.shutdown.is_triggered() {
            let mut e = self.events.lock().unwrap();
            if e.cancel.is_some() {
                e.next_slot.get_or_insert(self.idx);
            }
        }
        // Model a live feed even when setup fsync is slow.
        let mut b = self.sim.fetch_book(now).await?;
        b.source_ms = now;
        b.receipt_ms = now;
        Ok(b)
    }
    async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
        if self.sim.account_queries() == 1 && matches!(self.idx, 0 | 1 | B) {
            // Start flat, then report paired positions on the first periodic sweep.
            self.sim
                .set_position(if self.is_primary { d(SIZE) } else { -d(SIZE) });
        }
        let mut st = self.sim.fetch_account(now).await?;
        if self.idx == B && !self.is_primary && st.position_qty.is_zero() {
            if self.stale && self.events.lock().unwrap().discovered.is_none() {
                // The TTL snapshot is still balanced. Only a fresh round can see the loss.
                st.position_qty = -d(SIZE);
                return Ok(st);
            }
            self.events
                .lock()
                .unwrap()
                .discovered
                .get_or_insert_with(Instant::now);
        }
        Ok(st)
    }
    async fn fetch_account_since(&self, now: u64, _: Instant) -> Result<VenueAccountState> {
        let st = self.sim.fetch_account(now).await?;
        if self.idx == B && !self.is_primary && st.position_qty.is_zero() {
            let mut e = self.events.lock().unwrap();
            if e.discovered.is_some() {
                e.confirmed.get_or_insert_with(Instant::now);
            } else if e.first.is_some() {
                e.discovered = Some(Instant::now());
            }
        }
        Ok(st)
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        if self.is_primary && !self.shutdown.is_triggered() {
            let mut e = self.events.lock().unwrap();
            match (self.idx, req.tif) {
                (0 | 1, OrderTimeInForce::PostOnly) => {
                    // Anchor the fault to the first actual ALO in either slot.
                    let first = *e.first_slot.get_or_insert(self.idx) == self.idx;
                    if first {
                        assert_eq!(self.b_hedge.position(), -d(SIZE));
                        if self.inject {
                            self.b_hedge.set_position(Decimal::ZERO);
                        }
                        e.first.get_or_insert_with(Instant::now);
                        e.first_attempts += 1;
                    } else {
                        e.second.get_or_insert_with(Instant::now);
                    }
                    self.sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
                        fill_on_cancel_ratio: if first && !self.inject {
                            Decimal::ZERO
                        } else {
                            Decimal::ONE
                        },
                    });
                }
                (B, OrderTimeInForce::Ioc) if req.reduce_only => {
                    e.reduce.get_or_insert_with(Instant::now);
                }
                _ => (),
            }
            if (!self.inject || e.reduce.is_some()) && e.second.is_some() {
                self.shutdown.trigger();
            }
        }
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    async fn cancel_order(&self, id: &str, oid: Option<&str>) -> Result<()> {
        if self.is_primary {
            let mut e = self.events.lock().unwrap();
            if e.first_slot == Some(self.idx) {
                e.cancel.get_or_insert_with(Instant::now);
            }
        }
        self.sim.cancel_order(id, oid).await
    }
    async fn query_order_terminal(
        &self,
        id: &str,
        oid: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.sim.query_order_terminal(id, oid).await
    }
}

async fn run_serial_handoff(inject: bool, stale: bool) -> Result<()> {
    let portfolio = build_38_slot_portfolio(Arc::default());
    let b_hedge = portfolio[B].2.sim.clone();
    let shutdown = ShutdownLatch::new();
    let events = Arc::new(Mutex::new(Events::default()));
    let mut pairs = Vec::new();
    for (idx, (coord, p, h)) in portfolio.into_iter().enumerate() {
        let mut cfg = coord.config().clone();
        if idx < 2 {
            cfg.passive_exit_wait_ms = if stale { 3500 } else { 60 };
            p.sim.set_book(mk_book(T0, "100.005", "100.025"));
            h.sim.set_book(mk_book(T0, "99.99", "100.00"));
        }
        let leg = |sim, is_primary| LoopLeg {
            sim,
            idx,
            is_primary,
            events: events.clone(),
            b_hedge: b_hedge.clone(),
            shutdown: shutdown.clone(),
            inject,
            stale,
        };
        pairs.push((cfg, leg(p.sim, true), leg(h.sim, false)));
    }
    let dir = std::env::temp_dir().join(format!("pb-delay-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 30,
        max_duration_secs: Some(3),
        ..Default::default()
    };
    let report = run_guarded_portfolio_loop_with_drain(
        "delay_38",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 500.0,
            max_venue_margin_util: 0.9,
            max_venue_leverage: 2.0,
        },
        pairs,
        &opts,
        shutdown,
        ShutdownLatch::new(),
        fx_one,
    )
    .await;
    std::fs::remove_dir_all(dir)?;
    let report = report?;
    assert_eq!(report.stop_reason, "shutdown_signal");
    assert!(report.all_clean_shutdown_verified);
    let e = events.lock().unwrap();
    let first = e.first.expect("first passive order");
    let cancel = e.cancel.expect("first cancellation");
    let second = e.second.expect("other slot's passive order");
    assert!(first <= cancel && cancel <= second, "{e:?}");
    if !inject {
        assert_eq!(e.next_slot, Some(1 - e.first_slot.unwrap()), "{e:?}");
        assert!(second > first && e.reduce.is_none(), "{e:?}");
        return Ok(());
    }
    assert_eq!(e.first_attempts, 1, "repeated fault injection: {e:?}");
    let timeline = [e.cancel, e.discovered, e.confirmed, e.reduce, e.second]
        .map(|t| t.unwrap_or_else(|| panic!("missing milestone: {e:?}")));
    assert!(
        timeline.is_sorted(),
        "passive exit preceded urgent reduction: {e:?}"
    );
    if stale {
        assert!(timeline[0] - first < Duration::from_millis(3500));
    }
    let micros = timeline.map(|t| (t - first).as_micros());
    eprintln!("stale={stale} from first ALO (µs), cancel/read1/read2/reduce/second: {micros:?}");
    Ok(())
}

#[tokio::test]
async fn delay_38_periodic_sweep_precedes_second_passive_exit() -> Result<()> {
    run_serial_handoff(true, false).await?;
    run_serial_handoff(true, true).await
}

#[tokio::test]
async fn delay_38_clean_sweep_resumes_behind_a_zero_fill() -> Result<()> {
    run_serial_handoff(false, false).await
}

// Tokio timers drive real ALO supervision, simulated account RTT and order latency.
// The test orchestrates deadlines; the real loop test above checks the scheduler.
use tokio::time::{Instant as SimInstant, advance, sleep};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trial {
    Normal,
    StaleFirstRead,
    AfterCheckpoint,
    StaleAfterCheckpoint,
    FailedFirstRead,
    TwoResiduals,
}

#[derive(Default, Debug)]
struct Trace {
    book_delay: Duration,
    cancel: Option<SimInstant>,
    read1: Option<SimInstant>,
    read2: Option<SimInstant>,
    request: Option<SimInstant>,
    filled: Option<SimInstant>,
    hide_terminal: bool,
}

struct TimedPrimary {
    p: FenceCoalescingPort,
    idx: usize,
    trace: Arc<Mutex<Trace>>,
}

#[async_trait]
impl VenuePort for TimedPrimary {
    fn spec(&self) -> &VenueMarketSpec {
        self.p.spec()
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        let delay = self.trace.lock().unwrap().book_delay;
        if !delay.is_zero() {
            sleep(delay).await;
        }
        self.p.fetch_book(now).await
    }
    async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
        self.p.fetch_account(now).await
    }
    async fn fetch_account_since(&self, now: u64, fence: Instant) -> Result<VenueAccountState> {
        if self.idx == B {
            // Read 1 found an imbalance. A 350ms confirmation RTT exceeds the
            // *post-confirmation* SLA and must not be charged to the action.
            self.trace.lock().unwrap().read1 = Some(SimInstant::now());
            sleep(Duration::from_millis(350)).await;
            self.trace.lock().unwrap().read2 = Some(SimInstant::now());
        }
        self.p.fetch_account_since(now, fence).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        if self.idx == B {
            assert!(req.reduce_only && !req.is_buy && req.qty == d(SIZE));
            self.trace.lock().unwrap().request = Some(SimInstant::now());
            sleep(Duration::from_millis(40)).await;
        }
        let res = self.p.submit_order(req).await?;
        if self.idx == B {
            self.trace.lock().unwrap().filled = Some(SimInstant::now());
        }
        Ok(res)
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.p.cancel_all().await
    }
    async fn cancel_order(&self, id: &str, oid: Option<&str>) -> Result<()> {
        self.trace.lock().unwrap().cancel = Some(SimInstant::now());
        sleep(Duration::from_millis(80)).await;
        self.p.sim.cancel_order(id, oid).await
    }
    async fn query_order_terminal(
        &self,
        id: &str,
        oid: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        if self.trace.lock().unwrap().hide_terminal {
            return Ok(None);
        }
        self.p.sim.query_order_terminal(id, oid).await
    }
}

#[derive(Clone, Copy)]
struct Scenario {
    trial: Trial,
    wait: u64,
    inject: u64,
    action_delay: u64,
}

async fn replay(s: Scenario) -> Result<()> {
    let Scenario {
        trial,
        wait,
        inject,
        action_delay,
    } = s;
    let mut coords = Vec::new();
    let trace = Arc::new(Mutex::new(Trace::default()));
    for (idx, (old, p, h)) in build_38_slot_portfolio(Arc::default())
        .into_iter()
        .enumerate()
    {
        let mut cfg = old.config().clone();
        if idx == 0 {
            cfg.passive_exit_wait_ms = wait;
            p.sim.set_book(mk_book(T0, "100.005", "100.025"));
            h.sim.set_book(mk_book(T0, "99.99", "100.00"));
            if wait > 0 {
                p.sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
                    fill_on_cancel_ratio: Decimal::ZERO,
                });
            }
        }
        if matches!(idx, 0 | B) || (trial == Trial::TwoResiduals && idx == 37) {
            p.sim.set_position(d(SIZE));
            h.sim.set_position(-d(SIZE));
        }
        let p = TimedPrimary {
            p,
            idx,
            trace: trace.clone(),
        };
        let mut c = PairBasisCoordinator::new(cfg, p, h, 1000., utc_day_from_ms(T0), None)?;
        c.reconcile_from_venues(T0).await?;
        coords.push(c);
    }
    let origin = SimInstant::now();
    let now = || T0 + origin.elapsed().as_millis() as u64;
    // Inject either just before an imminent checkpoint, or during a full
    // unshortened wait. Never pretend a change after a completed sweep was visible.
    let after = matches!(trial, Trial::AfterCheckpoint | Trial::StaleAfterCheckpoint);
    let due_ms = if after || inject <= 70 { 50 } else { 3500 };
    let due = origin + Duration::from_millis(due_ms);
    coords[0].set_passive_reconcile_at(Some(due));
    let b = coords[B].hedge_port().clone();
    let c = coords[37].hedge_port().clone();
    let external = || {
        b.sim.set_position(Decimal::ZERO);
        match trial {
            Trial::FailedFirstRead => b.sim.fail_next_account_queries(1),
            Trial::StaleFirstRead | Trial::StaleAfterCheckpoint => b.inject_read1_glitch(-d(SIZE)),
            Trial::TwoResiduals => c.sim.set_position(Decimal::ZERO),
            Trial::Normal | Trial::AfterCheckpoint => (),
        }
        SimInstant::now()
    };
    let (exit, change) = tokio::join!(
        async {
            coords[0]
                .step_live(&VirtualClock::new(now()), fx_one, |_| None)
                .await
        },
        async {
            if after {
                return None;
            }
            if inject > 0 {
                sleep(Duration::from_millis(inject)).await;
            }
            Some(external())
        }
    );
    let exit = exit?;
    if wait > 0 {
        assert!(matches!(exit, PairStepOutcome::Hold { .. }), "{exit:?}");
        assert_eq!(coords[0].primary_port().p.sim.cancel_calls(), 1);
        let cancel = trace.lock().unwrap().cancel.unwrap();
        assert_eq!(cancel, due);
        if let Some(change) = change {
            assert_eq!(change > cancel, inject > due_ms);
        }
    } else {
        assert!(matches!(exit, PairStepOutcome::PairedExecuted { .. }));
    }
    if SimInstant::now() < due {
        // No passive wait: an ordinary 100 ms poll is capped to the checkpoint.
        telemetry::sleep_interruptible(&ShutdownLatch::new(), due - SimInstant::now()).await;
    }
    let mut tele = telemetry::PortfolioTelemetry::from_env("delay_38_sim", T0);
    let mut sweep = reconcile::ReconcileSweepState::default();
    let period = Duration::from_secs(30);
    let truncated = coords[0].finish_passive_checkpoint();
    sweep.record_passive_end(truncated, due.into_std(), (due - period).into_std(), period);
    let (change, due) = if let Some(change) = change {
        (change, due)
    } else {
        // Same external event and +50ms deadline as the old uninterruptible ALO.
        // A change after this clean sweep needs the one-shot held-slot check.
        let early = sweep.advance(&mut coords, &mut tele, now, || false).await;
        assert!(early.completed && !early.urgent_imbalance && early.first_err.is_none());
        assert_eq!(origin.elapsed(), Duration::from_millis(480));
        let anchor = reconcile::completed_period_anchor(
            (due - period).into_std(),
            30_000,
            SimInstant::now().into_std(),
        );
        assert_eq!(anchor, due.into_std());
        let next = SimInstant::from_std(sweep.checkpoint_at(anchor + period));
        assert_eq!(next - origin, Duration::from_millis(3580));
        advance(Duration::from_millis(inject) - origin.elapsed()).await;
        let event = external();
        advance(next - SimInstant::now()).await;
        assert!(sweep.take_held_checkpoint(next.into_std(), false));
        assert_eq!(sweep.checkpoint_at(anchor + period), anchor + period);
        (event, next)
    };
    let overdue = SimInstant::now().duration_since(due).as_millis();
    let mut step = if after {
        let flat_reads = coords[1].hedge_port().sim.account_queries();
        let s = sweep
            .advance_held(&mut coords, &mut tele, now, || false)
            .await;
        assert_eq!(flat_reads, coords[1].hedge_port().sim.account_queries());
        assert!(s.pending_only);
        s
    } else {
        sweep.advance(&mut coords, &mut tele, now, || false).await
    };
    if trial == Trial::FailedFirstRead {
        assert!(!step.urgent_imbalance && step.completed && step.first_err.is_some());
        assert!(coords[B].has_pending_position_confirmation());
        assert!(coords[B].confirmed_unplanned_residual_since_ms().is_none());
        let q = b.sim.account_queries();
        // Generic injected failures are hard errors; honor their exact 250ms cooldown.
        advance(Duration::from_millis(249)).await;
        assert!(!reconcile::has_ready_pending_reconcile(
            &coords,
            &tele,
            now()
        ));
        assert_eq!(b.sim.account_queries(), q);
        advance(Duration::from_millis(1)).await;
        assert!(reconcile::has_ready_pending_reconcile(
            &coords,
            &tele,
            now()
        ));
        step = sweep
            .advance_pending(&mut coords, &mut tele, now, || false)
            .await;
    }
    assert!(step.urgent_imbalance && !step.completed, "{step:?}");
    assert_eq!(sweep.next_slot_idx(), Some(B + 1));
    let confirmed = coords[B].confirmed_unplanned_residual_since_ms().unwrap();
    assert_eq!(confirmed, now());
    assert_eq!(
        telemetry::prioritize_slot_indices(&coords, now(), &mut fx_one)[0],
        B
    );
    advance(Duration::from_millis(action_delay)).await;
    let p = coords[B].primary_port().p.sim.clone();
    p.set_book(mk_book(now(), "100.00", "100.02"));
    b.sim.set_book(mk_book(now(), "100.00", "100.02"));
    let out = coords[B]
        .step_live(&VirtualClock::new(now()), fx_one, |_| None)
        .await?;
    {
        let e = trace.lock().unwrap();
        let detection = e.read1.unwrap().duration_since(change).as_millis();
        let read2 = e.read2.unwrap();
        let rtt = read2.duration_since(e.read1.unwrap()).as_millis();
        assert!(rtt >= 350);
        assert_eq!(
            confirmed,
            T0 + read2.duration_since(origin).as_millis() as u64
        );
        let first_check = if after {
            3580
        } else {
            due_ms + if wait == 0 { 0 } else { 80 }
        };
        let retry = match trial {
            Trial::StaleFirstRead | Trial::StaleAfterCheckpoint => 350,
            Trial::FailedFirstRead => 250 + 350, // Cooldown plus fresh read.
            _ => 0,
        };
        assert_eq!(detection, u128::from(first_check - inject + retry));
        if action_delay > 200 {
            assert!(
                matches!(out, PairStepOutcome::HaltedRisk { .. }) && coords[B].is_halted(),
                "{out:?}"
            );
            assert!(p.submitted_orders().is_empty() && e.request.is_none());
            return Ok(());
        }
        let action = e.request.unwrap().duration_since(read2).as_millis();
        let balanced = e.filled.unwrap().duration_since(read2).as_millis();
        assert_eq!(action, u128::from(action_delay));
        assert!(balanced >= action + 40);
        eprintln!(
            "{trial:?} A wait={wait} injection={inject} overdue={overdue} change→read1={detection} read1→read2={rtt} read2→request={action} read2→balanced={balanced} ms"
        );
    }
    assert!(
        matches!(out, PairStepOutcome::SingleLegReduced { .. }),
        "{out:?}"
    );
    assert!(p.position().is_zero() && b.sim.position().is_zero());
    assert_eq!(p.submitted_orders().len(), 1);
    assert!(b.sim.submitted_orders().is_empty());
    let tail = sweep.advance(&mut coords, &mut tele, now, || false).await;
    assert!(
        tail.resumed && tail.first_err.is_none() && (tail.completed || tail.urgent_imbalance),
        "{tail:?}"
    );
    assert_eq!(tail.urgent_imbalance, trial == Trial::TwoResiduals);
    if trial == Trial::TwoResiduals {
        assert_eq!(
            telemetry::prioritize_slot_indices(&coords, now(), &mut fx_one)[0],
            37
        );
        let out = coords[37]
            .step_live(&VirtualClock::new(now()), fx_one, |_| None)
            .await?;
        assert!(
            matches!(out, PairStepOutcome::SingleLegReduced { .. }),
            "{out:?}"
        );
        assert!(coords[37].primary_port().p.sim.position().is_zero());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn delay_38_alo_replay_and_post_confirmation_sla() -> Result<()> {
    use Trial::*;
    for (trial, wait, inject, action_delay) in [
        (Normal, 0, 0, 0),
        (Normal, 3500, 0, 0),
        (Normal, 3500, 25, 0),
        (Normal, 3500, 49, 0),
        (Normal, 3500, 70, 0),
        (StaleFirstRead, 3500, 25, 0),
        (AfterCheckpoint, 3500, 1750, 0),
        (AfterCheckpoint, 3500, 3499, 0),
        (AfterCheckpoint, 3500, 3520, 0),
        (StaleAfterCheckpoint, 3500, 1750, 0),
        (Normal, 3500, 1750, 0),
        (Normal, 3500, 3499, 0),
        (Normal, 3500, 3520, 0),
        (StaleFirstRead, 3500, 1750, 0),
        (FailedFirstRead, 3500, 1750, 0),
        (TwoResiduals, 3500, 1750, 0),
        (Normal, 3500, 1750, 200),
        (Normal, 3500, 1750, 201),
    ] {
        replay(Scenario {
            trial,
            wait,
            inject,
            action_delay,
        })
        .await?;
    }
    Ok(())
}

#[test]
fn delay_38_nominal_period_skips_missed_deadlines_without_drift() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut anchor = start;
    for (elapsed, expected) in [(30430, 30000), (60430, 60000), (155000, 150000)] {
        anchor = reconcile::completed_period_anchor(anchor, 30_000, at(elapsed));
        assert_eq!(anchor, at(expected));
    }
    let mut sweep = reconcile::ReconcileSweepState::default();
    let period = Duration::from_secs(30);
    sweep.record_passive_end(Some(at(33580)), at(30000), start, period);
    assert!(!sweep.take_held_checkpoint(at(33579), false));
    assert!(sweep.take_held_checkpoint(at(33580), false));
    sweep.record_passive_end(Some(at(37000)), at(33580), at(30000), period);
    assert_eq!(sweep.checkpoint_at(at(60000)), at(60000));
    sweep.record_passive_end(Some(at(90000)), at(60000), at(30000), period);
    assert!(!sweep.take_held_checkpoint(at(90000), false));
    sweep.record_passive_end(Some(at(93580)), at(90000), at(60000), period);
    assert!(!sweep.take_held_checkpoint(at(120000), true));
    assert!(!sweep.take_held_checkpoint(at(120001), false));
}

#[tokio::test]
async fn delay_38_held_snapshots_share_one_extra_round_and_honor_cooldown() -> Result<()> {
    let shared = Arc::new(SharedVenueFenceBook::default());
    let mut coords = Vec::new();
    for (mut c, p, h) in build_38_slot_portfolio(shared.clone()) {
        p.sim.set_position(d(SIZE));
        h.sim.set_position(-d(SIZE));
        c.reconcile_from_venues(T0).await?;
        coords.push(c);
    }
    let mut tele = telemetry::PortfolioTelemetry::from_env("delay_rounds", T0);
    let mut sweep = reconcile::ReconcileSweepState::default();
    let normal = sweep
        .advance(&mut coords, &mut tele, || T0 + 100, || false)
        .await;
    assert!(normal.completed && normal.first_err.is_none() && !normal.urgent_imbalance);
    assert_eq!(
        shared.total_acct_rounds(),
        3,
        "a shared fence per venue, even with all slots held"
    );
    for c in &coords {
        assert!(!c.has_pending_position_confirmation());
        for leg in [c.primary_port(), c.hedge_port()] {
            assert_eq!(leg.sim.account_queries(), 3, "seed + ordinary + fresh");
        }
    }
    shared.set_fail_429("trade_xyz", true);
    let failed = sweep
        .advance(&mut coords, &mut tele, || T0 + 200, || false)
        .await;
    assert!(failed.completed && failed.rate_limited);
    assert!(
        coords
            .iter()
            .all(PairBasisCoordinator::has_pending_position_confirmation)
    );
    assert_eq!(shared.total_acct_rounds(), 3);
    let start = Instant::now();
    let due = tele.checkpoint_at(&coords, start, Duration::from_secs(30), T0 + 200);
    assert!(due >= start + Duration::from_secs(2));
    assert!(due <= Instant::now() + Duration::from_secs(2));
    let cooler = sweep
        .advance_pending(&mut coords, &mut tele, || T0 + 2199, || false)
        .await;
    assert!(cooler.completed && !cooler.queried_any);
    assert_eq!(shared.total_acct_rounds(), 3);
    assert!(
        SiblingBudgetSnapshot::capture(&coords, 0, "trade_xyz", "entropy")
            .pending_position_confirmation
    );
    let recovered = sweep
        .advance_pending(&mut coords, &mut tele, || T0 + 2200, || false)
        .await;
    assert!(recovered.completed && recovered.queried_any && recovered.first_err.is_none());
    assert!(
        coords
            .iter()
            .all(|c| !c.has_pending_position_confirmation())
    );
    assert_eq!(
        shared.total_acct_rounds(),
        9,
        "pending read and follow-up use distinct shared rounds"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn delay_38_slow_books_cannot_start_entry_after_checkpoint() -> Result<()> {
    for lag in [74, 75, 125] {
        let (old, p, h) = build_38_slot_portfolio(Arc::default()).remove(0);
        h.sim.set_book(mk_book(T0, "100.20", "100.21"));
        let port = TimedPrimary {
            p: p.clone(),
            idx: 0,
            trace: Arc::new(Mutex::new(Trace {
                book_delay: Duration::from_millis(lag),
                ..Trace::default()
            })),
        };
        let mut c = PairBasisCoordinator::new(
            old.config().clone(),
            port,
            h.clone(),
            1000.,
            utc_day_from_ms(T0),
            None,
        )?;
        c.reconcile_from_venues(T0).await?;
        c.set_passive_reconcile_at(Some(SimInstant::now() + Duration::from_millis(75)));
        let res = c
            .step_live(&VirtualClock::new(T0), fx_one, |_| None)
            .await?;
        if lag < 75 {
            assert!(
                matches!(res, PairStepOutcome::PairedExecuted { .. }),
                "{res:?}"
            );
        } else {
            assert!(
                matches!(res, PairStepOutcome::Hold { ref reason } if reason == "reconcile_due"),
                "{res:?}"
            );
            assert!(p.sim.submitted_orders().is_empty() && h.sim.submitted_orders().is_empty());
            assert!(!c.core().in_flight());
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn delay_38_checkpoint_never_abandons_late_fill_or_lost_terminal() -> Result<()> {
    for (after, hidden, fill) in [
        (0, false, false),
        (50, false, true),
        (50, true, true),
        (4000, false, false),
    ] {
        let (old, p, h) = build_38_slot_portfolio(Arc::default()).remove(0);
        let mut cfg = old.config().clone();
        cfg.passive_exit_wait_ms = 3500;
        p.sim.set_position(d(SIZE));
        h.sim.set_position(-d(SIZE));
        p.sim.set_book(mk_book(T0, "100.005", "100.025"));
        h.sim.set_book(mk_book(T0, "99.99", "100.00"));
        p.sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: if fill { Decimal::ONE } else { Decimal::ZERO },
        });
        let trace = Arc::new(Mutex::new(Trace {
            hide_terminal: hidden,
            ..Trace::default()
        }));
        let port = TimedPrimary {
            p: p.clone(),
            idx: 0,
            trace: trace.clone(),
        };
        let mut c =
            PairBasisCoordinator::new(cfg, port, h.clone(), 1000., utc_day_from_ms(T0), None)?;
        c.reconcile_from_venues(T0).await?;
        let start = SimInstant::now();
        c.set_passive_reconcile_at(Some(start + Duration::from_millis(after)));
        let res = c
            .step_live(&VirtualClock::new(T0), fx_one, |_| None)
            .await?;
        if after == 0 {
            assert!(
                matches!(res,PairStepOutcome::Hold{ref reason} if reason=="reconcile_due"),
                "{res:?}"
            );
            assert!(p.sim.submitted_orders().is_empty() && h.sim.submitted_orders().is_empty());
            assert_eq!(p.sim.cancel_calls(), 0);
            assert!(!c.core().in_flight());
            continue;
        }
        assert_eq!(p.sim.submitted_orders().len(), 1);
        assert_eq!(p.sim.cancel_calls(), 1);
        assert_eq!(
            trace.lock().unwrap().cancel.unwrap() - start,
            Duration::from_millis(after.min(3500))
        );
        if hidden {
            assert!(
                matches!(res, PairStepOutcome::HaltedUncertain { .. }),
                "{res:?}"
            );
            assert!(c.is_halted() && h.sim.submitted_orders().is_empty());
            assert!(start.elapsed() >= Duration::from_millis(50 + 80 + 1050));
        } else if fill {
            assert!(
                matches!(res, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
                "{res:?}"
            );
            assert_eq!(h.sim.submitted_orders().len(), 1);
            assert!(p.sim.position().is_zero() && h.sim.position().is_zero());
        } else {
            assert!(matches!(res, PairStepOutcome::Hold { .. }));
            assert!(h.sim.submitted_orders().is_empty());
        }
    }
    Ok(())
}
