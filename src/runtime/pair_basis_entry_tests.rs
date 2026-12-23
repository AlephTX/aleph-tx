//! Deterministic barriers around the last revocable boundary of a new pair.

use super::*;
use crate::runtime::venue_port::{
    BeforeSend, LegRole, OrderTimeInForce,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::pair_basis::PairStepOutcome;
use aleph_domain::VirtualClock;
use aleph_exec::journal::ExecutionJournalRecord as Record;
use tokio::sync::Notify;

const OPEN: u64 = 1_797_345_000_000; // 2026-12-15 09:30 New York

#[derive(Default)]
struct Pause {
    reached: Notify,
    resume: Notify,
}

impl Pause {
    async fn wait(&self) {
        self.reached.notify_one();
        self.resume.notified().await;
    }
}

#[derive(Clone)]
struct TestPort {
    sim: SimVenuePort,
    fetched: Option<Arc<Pause>>,
    prepared: Option<Arc<Pause>>,
    filled: Option<Arc<Pause>>,
    passive: Option<Arc<Pause>>,
}

impl TestPort {
    fn new(spec: &VenueMarketSpec, ts: u64, bid: i64) -> Result<Self> {
        let port = Self {
            sim: SimVenuePort::new(spec.clone(), 500.0)?,
            fetched: None,
            prepared: None,
            filled: None,
            passive: None,
        };
        port.quote(ts, bid)?;
        Ok(port)
    }

    fn quote(&self, ts: u64, bid: i64) -> Result<()> {
        self.sim.set_book(NormalizedLegBook::from_l1(
            ts,
            ts,
            Decimal::new(bid, 2),
            Decimal::TEN,
            Decimal::new(bid + 1, 2),
            Decimal::TEN,
        )?);
        Ok(())
    }
}

#[async_trait]
impl VenuePort for TestPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        let book = self.sim.fetch_book(now).await?;
        if let Some(pause) = &self.fetched {
            pause.wait().await;
        }
        Ok(book)
    }
    async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
        self.sim.fetch_account(now).await
    }
    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before_send: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        if let Some(pause) = &self.prepared {
            pause.wait().await;
        }
        before_send(req, None)?;
        self.submit_order(req).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        if req.tif == OrderTimeInForce::PostOnly
            && let Some(pause) = &self.passive
        {
            pause.wait().await;
        }
        let res = self.sim.submit_order(req).await?;
        if !req.reduce_only
            && let Some(pause) = &self.filled
        {
            pause.wait().await;
        }
        Ok(res)
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    async fn cancel_order(&self, id: &str, oid: Option<&str>) -> Result<()> {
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

fn no_fx(_: &str, _: &str, _: u64) -> Option<FxQuote> {
    panic!("same-currency slots must not query FX")
}

fn config() -> PairBasisConfig {
    let mut cfg = base_cfg();
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg
}

fn coordinator(
    cfg: PairBasisConfig,
    p: &TestPort,
    h: &TestPort,
    journal: Option<ExecutionJournal>,
) -> Result<PairBasisCoordinator<TestPort, TestPort>> {
    PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1000.,
        utc_day_from_ms(OPEN),
        journal,
    )
}

async fn release<T>(
    task: impl Future<Output = Result<T>>,
    pause: &Pause,
    inject: impl FnOnce(),
) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (result, ()) = tokio::join!(task, async {
            pause.reached.notified().await;
            inject();
            pause.resume.notify_one();
        });
        result
    })
    .await?
}

#[tokio::test(start_paused = true)]
async fn latch_during_fetch_or_preparation_stops_first_order_before_pending() -> Result<()> {
    for (during_fetch, reason) in [(true, "drain_signal"), (false, "shutdown_signal")] {
        let cfg = config();
        let mut p = TestPort::new(&cfg.primary, OPEN, 9_999)?;
        let h = TestPort::new(&cfg.hedge, OPEN, 10_025)?;
        let pause = Arc::new(Pause::default());
        if during_fetch {
            p.fetched = Some(pause.clone());
        } else {
            p.prepared = Some(pause.clone());
        }
        let clock = VirtualClock::new(OPEN);
        let latch = ShutdownLatch::new();
        let mut coord = coordinator(cfg, &p, &h, None)?;
        let out = release(
            coord.step_live(&clock, no_fx, |_| latch.is_triggered().then_some(reason)),
            &pause,
            || latch.trigger(),
        )
        .await?;
        assert!(
            matches!(out, PairStepOutcome::Hold {reason: ref r} if r == reason),
            "{out:?}"
        );
        assert!(p.sim.submitted_orders().is_empty() && h.sim.submitted_orders().is_empty());
        assert!(!coord.core().in_flight() && !coord.is_halted());
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_after_durable_pending_records_same_id_cancellation_without_sending() -> Result<()>
{
    check_durable_cancel("shutdown_signal").await
}

#[tokio::test]
async fn checkpoint_crossed_inside_final_admission_cancels_pending_without_sending() -> Result<()> {
    check_durable_cancel("reconcile_due").await
}

async fn check_durable_cancel(expected: &'static str) -> Result<()> {
    let dir = std::env::temp_dir().join(format!("pair-entry-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir)?;
    let path = dir.join("mock.jsonl");
    let mut journal = ExecutionJournal::open_and_check_restart(&path)?;
    journal.write_session_start("mock", "test", "base", JournalNs(OPEN * 1_000_000))?;
    let records = || -> Vec<Record> {
        std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let cfg = config();
    let p = TestPort::new(&cfg.primary, OPEN, 9_999)?;
    let h = TestPort::new(&cfg.hedge, OPEN, 10_025)?;
    let mut coord = coordinator(cfg, &p, &h, Some(journal))?;
    let shutdown = ShutdownLatch::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(400);
    if expected == "reconcile_due" {
        coord.set_passive_reconcile_at(Some(deadline));
    }
    // The persisted record is the barrier, independent of how often admission is queried.
    let out = coord
        .step_live(&VirtualClock::new(OPEN), no_fx, |_| {
            if matches!(records().last(), Some(Record::IntentPendingCreate { .. })) {
                if expected == "reconcile_due" {
                    // The admission callback is synchronous, so paused Tokio time cannot advance.
                    std::thread::sleep(
                        deadline.saturating_duration_since(tokio::time::Instant::now()),
                    );
                } else {
                    shutdown.trigger();
                }
            }
            shutdown.is_triggered().then_some("shutdown_signal")
        })
        .await?;
    assert!(matches!(out, PairStepOutcome::Hold {ref reason} if reason==expected));
    assert!(matches!(records().as_slice(), [
        Record::SessionStart {..},
        Record::IntentPendingCreate {client_id: pending,..},
        Record::IntentCancelledLocally {client_id: cancelled,reason,..}
    ] if pending==cancelled && reason==expected));
    assert!(p.sim.submitted_orders().is_empty() && h.sim.submitted_orders().is_empty());
    assert!(!coord.core().in_flight() && !coord.is_halted());
    coord.verify_clean_shutdown(OPEN + 1).await?;
    drop(coord);
    assert_eq!(
        ExecutionJournal::open_and_check_restart(&path)?.unresolved_count(),
        0
    );
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn partial_first_fill_still_hedges_or_unwinds_after_drain() -> Result<()> {
    for reject in [false, true] {
        // A 0.24 order leaves 0.12 on each venue's 0.01 grid after a half fill.
        let mut cfg = config();
        cfg.clip_usd = 25.;
        cfg.max_order_usd = 25.;
        cfg.max_notional_usd = 25.;
        cfg.max_total_notional_usd = 25.;
        let mut p = TestPort::new(&cfg.primary, OPEN, 9_999)?;
        let h = TestPort::new(&cfg.hedge, OPEN, 10_025)?;
        let pause = Arc::new(Pause::default());
        p.filled = Some(pause.clone());
        p.sim
            .push_outcome(SimOrderOutcome::FillRatio(Decimal::new(5, 1)));
        if reject {
            h.sim
                .push_outcome(SimOrderOutcome::Reject("test".to_owned()));
        }
        let mut coord = coordinator(cfg, &p, &h, None)?;
        let drain = ShutdownLatch::new();
        let out = release(
            coord.step_live(&VirtualClock::new(OPEN), no_fx, |_| {
                drain.is_triggered().then_some("drain_signal")
            }),
            &pause,
            || {
                assert!(p.sim.position() > Decimal::ZERO && h.sim.submitted_orders().is_empty());
                drain.trigger();
            },
        )
        .await?;
        let second = h.sim.submitted_orders();
        assert_eq!(second.len(), 1);
        assert!(!second[0].reduce_only);
        assert!(
            matches!(out, PairStepOutcome::PairedExecuted {first_filled, second_filled, orphan_unwound, ..}
            if first_filled > Decimal::ZERO && first_filled < p.sim.submitted_orders()[0].qty &&
            (if reject {orphan_unwound==first_filled} else {second_filled==first_filled})),
            "{out:?}"
        );
        if reject {
            assert!(p.sim.submitted_orders()[1].reduce_only);
            assert_eq!(p.sim.position(), Decimal::ZERO);
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn passive_exit_then_drain_forbids_the_next_slot_in_the_same_sweep() -> Result<()> {
    let state_dir = std::env::temp_dir().join(format!("pair-drain-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: state_dir.clone(),
        poll_ms: 5,
        reconcile_interval_ms: 60_000,
        confirm_live_canary: true,
        ..Default::default()
    };
    let mut a = config();
    a.passive_exit_wait_ms = 3_500;
    let mut b = config();
    b.pair_id = "other".to_owned();
    b.primary.market = "xyz:MU".to_owned();
    b.hedge.market = "io:MU".to_owned();
    let ts = SystemClock.now_unix_ms();
    let mut pa = TestPort::new(&a.primary, ts, 9_999)?;
    let ha = TestPort::new(&a.hedge, ts, 10_025)?;
    let pb = TestPort::new(&b.primary, ts, 9_999)?;
    let hb = TestPort::new(&b.hedge, ts, 9_999)?;
    let entry = Arc::new(Pause::default());
    let exit = Arc::new(Pause::default());
    pa.filled = Some(entry.clone());
    pa.passive = Some(exit.clone());
    let drain = ShutdownLatch::new();
    let task = run_guarded_portfolio_loop_with_drain(
        "drain_between_slots",
        PortfolioRiskCaps::from_max_notional(100.),
        vec![(a, pa.clone(), ha), (b, pb.clone(), hb.clone())],
        &opts,
        ShutdownLatch::new(),
        drain.clone(),
        no_fx,
    );
    let converging = release(task, &entry, || {
        pa.quote(SystemClock.now_unix_ms(), 10_045).unwrap();
    });
    let report = release(converging, &exit, || {
        hb.quote(SystemClock.now_unix_ms(), 10_025).unwrap();
        drain.trigger();
    })
    .await?;
    assert_eq!(report.stop_reason, "drain_flat_complete");
    assert!(report.all_clean_shutdown_verified);
    assert_eq!(report.pairs[0].metrics.executed_entries, 1);
    assert_eq!(report.pairs[0].metrics.executed_exits, 1);
    assert_eq!(report.pairs[1].metrics.executed_entries, 0);
    assert!(
        pb.sim.book_queries() >= 2,
        "slot B must have reached its second sweep"
    );
    assert!(pb.sim.submitted_orders().is_empty() && hb.sim.submitted_orders().is_empty());
    std::fs::remove_dir_all(state_dir)?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn elapsed_fetch_and_preparation_count_against_book_and_toxicity_age() -> Result<()> {
    for (during_fetch, elapsed, tox_age, expected) in [
        (true, 3_500, 0, None),
        (true, 5_000, 0, None),
        (true, 5_001, 0, Some("stale_primary_book")),
        (false, 5_000, 0, None),
        (false, 5_001, 0, Some("stale_primary_book")),
        (false, 3_500, 3_500, None),
        (false, 3_501, 3_500, Some("toxicity_stale_entry_hedge")),
    ] {
        let mut cfg = config();
        cfg.toxicity_guard.enabled = tox_age > 0;
        cfg.toxicity_guard.max_entry_hedge_age_ms = tox_age;
        let mut p = TestPort::new(&cfg.primary, OPEN, 9_999)?;
        let h = TestPort::new(&cfg.hedge, OPEN, 10_025)?;
        let pause = Arc::new(Pause::default());
        if during_fetch {
            p.fetched = Some(pause.clone());
        } else {
            p.prepared = Some(pause.clone());
        }
        let clock = VirtualClock::new(OPEN);
        let mut coord = coordinator(cfg, &p, &h, None)?;
        let out = release(coord.step_live(&clock, no_fx, |_| None), &pause, || {
            clock.advance_ms(elapsed);
        })
        .await?;
        if let Some(expected) = expected {
            assert!(
                matches!(out, PairStepOutcome::Hold {ref reason} if reason==expected),
                "{out:?}"
            );
            assert!(!coord.core().in_flight() && p.sim.submitted_orders().is_empty());
        } else {
            assert!(
                matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
                "{out:?}"
            );
        }
        assert_eq!(coord.metrics().ticks, 1);
        assert_eq!(p.sim.book_queries(), 1);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn fresh_book_cannot_authorize_entry_after_session_transition() -> Result<()> {
    let cfg = config();
    let mut p = TestPort::new(&cfg.primary, OPEN - 1, 9_999)?;
    let h = TestPort::new(&cfg.hedge, OPEN - 1, 10_025)?;
    let pause = Arc::new(Pause::default());
    p.prepared = Some(pause.clone());
    let clock = VirtualClock::new(OPEN - 1);
    let mut coord = coordinator(cfg, &p, &h, None)?;
    let out = release(coord.step_live(&clock, no_fx, |_| None), &pause, || {
        clock.advance_ms(1);
    })
    .await?;
    assert!(
        matches!(out, PairStepOutcome::Hold {ref reason} if reason=="entry_clock_or_session_changed"),
        "{out:?}"
    );
    assert!(!coord.core().in_flight() && p.sim.submitted_orders().is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn changed_missing_or_expired_fx_requires_a_new_decision() -> Result<()> {
    let fresh = Some(FxQuote::new(1., 1., OPEN));
    for (elapsed, update, enter) in [
        (3_500, fresh, true),
        (3_501, fresh, false),
        (1, None, false),
        (1, Some(FxQuote::new(1.0001, 1., OPEN)), false),
        (1, Some(FxQuote::new(1., 1., OPEN + 1)), false),
        (1, Some(FxQuote::new(1., 0.95, OPEN)), false),
        (1, Some(FxQuote::new(1., 1., OPEN + 5_002)), false),
    ] {
        let mut cfg = config();
        cfg.primary.settlement_currency = Some("USDG".to_owned());
        cfg.cross_stablecoin_max_fx_age_ms = 3_500;
        let mut p = TestPort::new(&cfg.primary, OPEN, 9_999)?;
        let h = TestPort::new(&cfg.hedge, OPEN, 10_025)?;
        let pause = Arc::new(Pause::default());
        p.prepared = Some(pause.clone());
        let clock = VirtualClock::new(OPEN);
        let mut coord = coordinator(cfg, &p, &h, None)?;
        let fx = |_: &str, _: &str, ts| if ts == OPEN { fresh } else { update };
        let out = release(coord.step_live(&clock, fx, |_| None), &pause, || {
            clock.advance_ms(elapsed);
        })
        .await?;
        if enter {
            assert!(
                matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
                "{out:?}"
            );
            continue;
        }
        assert!(matches!(out, PairStepOutcome::Hold { .. }), "{out:?}");
        assert!(!coord.core().in_flight() && p.sim.submitted_orders().is_empty());
        let ts = clock.now_unix_ms();
        p.quote(ts, 9_999)?;
        h.quote(ts, 10_025)?;
        let retry = coord.step_live(&clock, |_, _, _| Some(FxQuote::new(1., 1., ts)), |_| None);
        let out = release(retry, &pause, || {}).await?;
        assert!(
            matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
            "{out:?}"
        );
        assert_eq!(p.sim.submitted_orders().len(), 1);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn checkpoint_blocks_new_passive_exit_but_finishes_cancel_race_hedge() -> Result<()> {
    for delay_ms in [0, 75] {
        let mut cfg = config();
        cfg.passive_exit_wait_ms = 3_500;
        let p = TestPort::new(&cfg.primary, OPEN, 9_999)?;
        let h = TestPort::new(&cfg.hedge, OPEN, 10_025)?;
        let clock = VirtualClock::new(OPEN);
        let mut coord = coordinator(cfg, &p, &h, None)?;
        let entry = coord.step_live(&clock, no_fx, |_| None).await?;
        assert!(matches!(
            entry,
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ));
        p.quote(OPEN, 10_045)?;
        p.sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ONE,
        });
        let due = tokio::time::Instant::now() + Duration::from_millis(delay_ms);
        coord.set_passive_reconcile_at(Some(due));
        let outcome = coord.step_live(&clock, no_fx, |_| None).await?;
        let truncated = coord.finish_passive_checkpoint();
        if delay_ms == 0 {
            assert!(
                matches!(outcome, PairStepOutcome::Hold { ref reason } if reason == "reconcile_due"),
                "{outcome:?}"
            );
            assert_eq!(p.sim.submitted_orders().len(), 1);
            assert_eq!(h.sim.submitted_orders().len(), 1);
        } else {
            assert!(truncated.is_some());
            assert!(
                tokio::time::Instant::now() >= due && due.elapsed() < Duration::from_millis(500)
            );
            assert_eq!(p.sim.cancel_calls(), 1);
            assert_eq!(p.sim.submitted_orders()[1].tif, OrderTimeInForce::PostOnly);
            assert_eq!(h.sim.submitted_orders().len(), 2);
            assert!(p.sim.position().is_zero() && h.sim.position().is_zero());
        }
    }
    Ok(())
}

struct CheckpointPort {
    inner: TestPort,
    book_delay_ms: u64,
    stop: ShutdownLatch,
}

#[async_trait]
impl VenuePort for CheckpointPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        if self.inner.sim.account_queries() == 1 {
            tokio::time::advance(Duration::from_millis(self.book_delay_ms)).await;
        }
        self.inner.fetch_book(now).await
    }
    async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
        if self.inner.sim.account_queries() == 1 {
            self.stop.trigger();
        }
        self.inner.fetch_account(now).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        if !req.reduce_only {
            self.stop.trigger();
        }
        self.inner.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.inner.cancel_all().await
    }
}

#[tokio::test(start_paused = true)]
async fn single_checkpoint_fences_entry_before_at_and_after_deadline() -> Result<()> {
    for delay in [74, 75, 125] {
        let cfg = config();
        let stop = ShutdownLatch::new();
        let p = CheckpointPort {
            inner: TestPort::new(&cfg.primary, OPEN, 9_999)?,
            book_delay_ms: delay,
            stop: stop.clone(),
        };
        let seen = p.inner.sim.clone();
        let h = TestPort::new(&cfg.hedge, OPEN, 10_025)?;
        let dir = std::env::temp_dir().join(format!("pair-checkpoint-{}", uuid::Uuid::new_v4()));
        let opts = PairBasisRunOptions {
            confirm_live_canary: true,
            state_dir: dir.clone(),
            reconcile_interval_ms: 75,
            poll_ms: 150,
            max_duration_secs: Some(5),
            ..Default::default()
        };
        let result = crate::runtime::pair_basis_runner::run_guarded_pair_loop_with_clock(
            cfg,
            p,
            h,
            &opts,
            stop,
            &VirtualClock::new(OPEN),
            |_| None,
        )
        .await;
        std::fs::remove_dir_all(dir)?;
        assert!(result?.clean_shutdown_verified);
        assert_eq!(
            seen.submitted_orders()
                .iter()
                .filter(|o| !o.reduce_only)
                .count(),
            usize::from(delay < 75),
            "delay={delay}"
        );
    }
    Ok(())
}
