//! Permanent Orbit Carbon adversarial regressions for non-blocking passive Leg-1 supervision:
//! - P0-1: Reconcile checkpoint truncation (`alo_reconcile_due`) & guard against mid-exit reconcile.
//! - P0-2: Async pre-shutdown drain (resolves `in_flight` & journal so flatten succeeds) +
//!   same-slot residual preemption (`alo_residual_preempt`).
//! - P0-3: Fail-closed hedge-book supervision on stale fast book, REST-only error, & crossed book.
//! - P1-1: `observe_supervised_leg_book` valuation refresh, jump-velocity tracking & `supervised_second`.
//! - P1-2: `metrics.executed_exits` parity & crash-safe immediate OID journaling while `StillActive`.
//! - P1-3: 20ms fast wake cadence on WS venues & retryable `cancel_order` in `Canceling`.
//! - P2-1: Long-wait passive DMS lease renewal (`>= 15s`).

use super::*;
use crate::runtime::pair_basis_portfolio::prioritize_slot_indices;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{OrderTimeInForce, VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::BasisToxicityGuardConfig;
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig, test_support};
use aleph_domain::VirtualClock;
use aleph_exec::journal::ExecutionJournal;

const T0: u64 = 1_760_000_000_000;

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    serde_json::from_value(serde_json::json!({
        "venue": venue.as_str(),
        "market": market,
        "maker_fee_bps": 0.3,
        "taker_fee_bps": 1.0
    }))
    .unwrap()
}

fn mk_nb_slot(
    pair_id: &str,
    sym: &str,
    journal: Option<ExecutionJournal>,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let mut a = test_support::test_spec(VenueKind::Arcus, &format!("{sym}-USD"));
    a.maker_fee_bps = 0.0;
    a.taker_fee_bps = 2.25;
    a.min_order_notional_usd = 10.0;
    let mut b = test_support::test_spec(VenueKind::TradeXyz, &format!("xyz:{sym}"));
    b.maker_fee_bps = 0.30;
    b.taker_fee_bps = 0.90;
    b.min_order_notional_usd = 10.0;
    let mut cfg: PairBasisConfig = test_support::test_cfg(pair_id, a.clone(), b.clone());
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.max_order_usd = 50.0;
    cfg.max_notional_usd = 60.0;
    cfg.max_total_notional_usd = 60.0;
    cfg.passive_exit_wait_ms = 2_500;
    cfg.non_blocking_passive_supervision = true;
    cfg.toxicity_guard = BasisToxicityGuardConfig {
        enabled: true,
        jump_window_ms: 1_000,
        max_hedge_abs_move_bps: 50.0,
        ..Default::default()
    };
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1_000.0, 20_370, journal).unwrap();
    (c, p, h)
}

#[tokio::test]
async fn nonblocking_38_slot_passive_exit_never_starves_sibling_unplanned_residual() {
    let p = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:NVDA"), 500.0).unwrap();
    let h = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:NVDA"), 500.0).unwrap();
    h.set_book(test_support::test_book_sz(
        1_700_000_000_000,
        "100.00",
        "50",
        "100.02",
        "50",
    ));
    h.set_fast_book_max_age_ms(Some(5_000));
    let t0 = Instant::now();
    let req = VenueOrderReq {
        client_order_id: "nb-exit-0".to_owned(),
        is_buy: false,
        qty: Decimal::ONE,
        limit_price: Decimal::from(100),
        tif: OrderTimeInForce::PostOnly,
        reduce_only: true,
    };
    let initial = VenueOrderResult {
        client_order_id: req.client_order_id.clone(),
        exchange_order_id: Some("ex-1".to_owned()),
        status: VenueOrderStatus::Resting,
        filled_qty: Decimal::ZERO,
        avg_fill_price: None,
        reason: None,
    };

    let mut sched = PassiveExitScheduler::new(38);
    sched.set(
        0,
        ActivePassiveExit::new(
            req,
            initial,
            LegRole::Primary,
            Decimal::ONE,
            2_500,
            -5.0,
            2.0,
            t0,
            true,
        ),
    );

    // P1-3: WS fast-terminal venue MUST still wake within 20ms (not 150ms).
    let wake_gap = sched
        .get_mut(0)
        .unwrap()
        .next_wake_at()
        .saturating_duration_since(t0);
    assert!(wake_gap <= Duration::from_millis(NONBLOCKING_FAST_WAKE_MS));

    let wall = Instant::now();
    let step = poll_passive_exit_once(
        sched.get_mut(0).unwrap(),
        &p,
        &h,
        1_700_000_000_010,
        t0 + Duration::from_millis(10),
    )
    .await
    .unwrap();
    assert!(matches!(step, PassiveStepResult::StillActive { .. }));
    assert!(wall.elapsed() < Duration::from_millis(50));

    // Slot 17 develops an unplanned residual -> Tier 3 MUST preempt Slot 0 (Tier 2).
    let mut residuals = vec![None; 38];
    residuals[17] = Some(1_700_000_000_040);
    let mut has_open = vec![false; 38];
    has_open[0] = true;
    has_open[5] = true;
    let edges = vec![1.0; 38];
    let order = sched.prioritize_indices(&residuals, &has_open, &edges);
    assert_eq!(order[0], 17);
    assert_eq!(order[1], 0);
    assert_eq!(order[2], 5);

    let expired = poll_passive_exit_once(
        sched.get_mut(0).unwrap(),
        &p,
        &h,
        1_700_000_002_600,
        t0 + Duration::from_millis(2_600),
    )
    .await
    .unwrap();
    assert!(matches!(
        expired,
        PassiveStepResult::StillActive { .. } | PassiveStepResult::Settled(_)
    ));
    assert!(matches!(
        sched.get_mut(0).unwrap().phase,
        PassiveExitPhase::Canceling { .. }
    ));
}

#[tokio::test]
async fn live_coordinator_nonblocking_passive_exit_yields_preempts_and_hedges_on_fill() {
    let (mut c_passive, p0, h0) = mk_nb_slot("nb_nvda", "NVDA", None);
    let (mut c_residual, p1, h1) = mk_nb_slot("nb_aapl", "AAPL", None);
    let (mut c_open, p2, h2) = mk_nb_slot("nb_msft", "MSFT", None);
    let (c_flat, _, _) = mk_nb_slot("nb_amzn", "AMZN", None);

    p0.set_position(Decimal::new(2, 1));
    h0.set_position(Decimal::new(-2, 1));
    c_passive.reconcile_from_venues(T0).await.unwrap();
    p0.set_fast_terminal_push(true);
    p0.push_outcome(SimOrderOutcome::RestThenFill { after_polls: 0 });
    h0.push_outcome(SimOrderOutcome::FillFull);
    p0.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.10",
        "50",
        "100.14",
        "50",
    ));
    h0.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.00",
        "50",
        "100.02",
        "50",
    ));

    p1.set_position(Decimal::new(2, 1));
    h1.set_position(Decimal::ZERO);
    c_residual.reconcile_from_venues(T0).await.unwrap();

    p2.set_position(Decimal::new(2, 1));
    h2.set_position(Decimal::new(-2, 1));
    c_open.reconcile_from_venues(T0).await.unwrap();

    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let t_wall = Instant::now();
    let out1 = c_passive
        .step_live(&VirtualClock::new(T0 + 150), fx, |_| None)
        .await
        .unwrap();
    assert!(t_wall.elapsed() < Duration::from_millis(50));
    assert_eq!(
        out1,
        PairStepOutcome::Hold {
            reason: "passive_exit_resting".to_owned()
        }
    );
    assert!(c_passive.has_active_passive_exit());
    assert!(c_passive.next_passive_wake_at().is_some());
    assert_eq!(p0.submitted_orders()[0].tif, OrderTimeInForce::PostOnly);

    // P0-1: reconcile_from_venues MUST refuse while an active passive exit is still resting.
    assert!(c_passive.reconcile_from_venues(T0 + 160).await.is_err());

    let coords = [c_passive, c_residual, c_open, c_flat];
    let mut fx_mut = fx;
    let order = prioritize_slot_indices(&coords, T0 + 160, &mut fx_mut);
    assert_eq!(order, vec![1, 0, 2, 3]);

    let [mut c_passive, _, _, _] = coords;
    let out2 = c_passive
        .step_live(&VirtualClock::new(T0 + 200), fx, |_| None)
        .await
        .unwrap();
    assert!(matches!(
        out2,
        PairStepOutcome::PairedExecuted {
            kind: "exit",
            first_leg_passive: true,
            ..
        }
    ));
    assert!(!c_passive.has_active_passive_exit());
    assert_eq!(c_passive.metrics().passive_exit_fills, 1);
    // P1-2: executed_exits must increment on settled non-blocking passive exit.
    assert_eq!(c_passive.metrics().executed_exits, 1);
    assert_eq!(p0.position(), Decimal::ZERO);
    assert_eq!(h0.position(), Decimal::ZERO);
}

#[tokio::test]
async fn p0_1_and_p0_2_reconcile_truncation_and_shutdown_drain_clear_inflight_and_journal() {
    let jpath = std::env::temp_dir().join(format!(
        "aleph_nb_shutdown_{}_{}.jsonl",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let (mut c, p, h) = mk_nb_slot("nb_shut", "NVDA", Some(journal));
    p.set_position(Decimal::new(2, 1));
    h.set_position(Decimal::new(-2, 1));
    c.reconcile_from_venues(T0).await.unwrap();
    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    p.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.10",
        "50",
        "100.14",
        "50",
    ));
    h.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.00",
        "50",
        "100.02",
        "50",
    ));

    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let out1 = c
        .step_live(&VirtualClock::new(T0 + 150), fx, |_| None)
        .await
        .unwrap();
    assert_eq!(
        out1,
        PairStepOutcome::Hold {
            reason: "passive_exit_resting".to_owned()
        }
    );
    assert!(c.has_active_passive_exit());
    assert!(c.core().in_flight());

    // A resting order is not a full release. Only its actual unfilled
    // request size can be compared with the original split tranche.
    let active = c.active_passive_exit.as_ref().unwrap();
    let requested = active.active.req.qty;
    assert_eq!(c.pending_rotation_qty(), Some(requested));
    c.active_passive_exit
        .as_mut()
        .unwrap()
        .active
        .progress
        .filled_qty = requested / Decimal::TWO;
    assert_eq!(c.pending_rotation_qty(), None);
    c.active_passive_exit
        .as_mut()
        .unwrap()
        .active
        .progress
        .filled_qty = Decimal::ZERO;

    // P0-2: Async pre-shutdown drain cancels, verifies terminal, journals IntentTerminal, and
    // clears `core.in_flight` so `flatten_for_shutdown_in` succeeds without halting!
    let drained = c
        .drain_active_passive_exit_for_shutdown(
            &|| T0 + 250,
            Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert!(drained.is_some());
    assert!(!c.has_active_passive_exit());
    assert!(!c.core().in_flight());
    assert!(!c.is_halted());
    assert_eq!(p.cancel_calls(), 1);
    assert_eq!(c.journal.as_ref().unwrap().unresolved_count(), 0);
    let _ = std::fs::remove_file(&jpath);
}

#[tokio::test]
async fn p0_1_reconcile_due_truncates_nonblocking_passive_exit_and_allows_clean_reconcile() {
    let jpath = std::env::temp_dir().join(format!(
        "aleph_nb_recdue_{}_{}.jsonl",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let (mut c, p, h) = mk_nb_slot("nb_recdue", "NVDA", Some(journal));
    p.set_position(Decimal::new(2, 1));
    h.set_position(Decimal::new(-2, 1));
    c.reconcile_from_venues(T0).await.unwrap();
    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    p.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.10",
        "50",
        "100.14",
        "50",
    ));
    h.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.00",
        "50",
        "100.02",
        "50",
    ));
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));

    // Reconcile checkpoint fires 250ms into a 2,500ms passive wait (wide margin against CI scheduler jitter).
    let due = tokio::time::Instant::now() + Duration::from_millis(250);
    c.set_passive_reconcile_at(Some(due));
    let out1 = c
        .step_live(&VirtualClock::new(T0 + 150), fx, |_| None)
        .await
        .unwrap();
    assert_eq!(
        out1,
        PairStepOutcome::Hold {
            reason: "passive_exit_resting".to_owned()
        }
    );
    assert!(c.has_active_passive_exit());

    tokio::time::sleep(Duration::from_millis(280)).await;
    let out2 = c
        .step_live(&VirtualClock::new(T0 + 200), fx, |_| None)
        .await
        .unwrap();
    assert!(matches!(out2, PairStepOutcome::Hold { .. }));
    assert!(!c.has_active_passive_exit());
    assert!(!c.core().in_flight());
    assert!(!c.is_halted());
    assert_eq!(p.cancel_calls(), 1);
    assert_eq!(c.journal.as_ref().unwrap().unresolved_count(), 0);
    // Truncated passive end must be populated so portfolio sweep preserves displaced window.
    assert!(c.finish_passive_checkpoint().is_some());
    // Subsequent periodic reconcile succeeds cleanly with 0 open orders!
    c.reconcile_from_venues(T0 + 250).await.unwrap();
    assert!(!c.is_halted());
    let _ = std::fs::remove_file(&jpath);
}

#[tokio::test]
async fn p0_3_and_p1_1_stale_fast_book_cancels_fail_closed_and_supervised_jump_updates_valuation() {
    // 1. Stale fast book (`try_read_fast_book == None`) MUST cancel immediately (`alo_book_stale`).
    let (mut c, p, h) = mk_nb_slot("nb_stale", "NVDA", None);
    p.set_position(Decimal::new(2, 1));
    h.set_position(Decimal::new(-2, 1));
    c.reconcile_from_venues(T0).await.unwrap();
    h.set_fast_book_max_age_ms(Some(500));
    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    p.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.10",
        "50",
        "100.14",
        "50",
    ));
    h.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.00",
        "50",
        "100.02",
        "50",
    ));
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let out1 = c
        .step_live(&VirtualClock::new(T0 + 150), fx, |_| None)
        .await
        .unwrap();
    assert_eq!(
        out1,
        PairStepOutcome::Hold {
            reason: "passive_exit_resting".to_owned()
        }
    );

    // Advance clock past `max_fast_book_age_ms` (500ms) without refreshing hedge book -> stale cancel!
    let out2 = c
        .step_live(&VirtualClock::new(T0 + 800), fx, |_| None)
        .await
        .unwrap();
    assert!(matches!(out2, PairStepOutcome::Hold { .. }));
    assert!(!c.has_active_passive_exit());
    assert_eq!(p.cancel_calls(), 1);

    // 2. Live supervised jump on fast book updates `open_notional_usd()` valuation & toxicity history.
    let (mut c2, p2, h2) = mk_nb_slot("nb_jump", "META", None);
    p2.set_position(Decimal::new(2, 1));
    h2.set_position(Decimal::new(-2, 1));
    c2.reconcile_from_venues(T0).await.unwrap();
    h2.set_fast_book_max_age_ms(Some(5_000));
    p2.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    p2.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.10",
        "50",
        "100.14",
        "50",
    ));
    h2.set_book(test_support::test_book_sz(
        T0 + 100,
        "100.00",
        "50",
        "100.02",
        "50",
    ));
    let _ = c2
        .step_live(&VirtualClock::new(T0 + 150), fx, |_| None)
        .await
        .unwrap();
    assert!(c2.has_active_passive_exit());

    // Hedge jumps to 110.00 (destroying exit edge) -> non-blocking step cancels AND updates valuation.
    let mut jumped = test_support::test_book_sz(T0 + 250, "110.00", "50", "110.02", "50");
    jumped.source_ms = T0 + 240;
    h2.set_book(jumped);
    let _ = c2
        .step_live(&VirtualClock::new(T0 + 260), fx, |_| None)
        .await
        .unwrap();
    assert!(!c2.has_active_passive_exit());
    assert_eq!(p2.cancel_calls(), 1);
    assert!(
        (c2.open_notional_usd() - 22.002).abs() < 1e-6,
        "supervised hedge jump must refresh open_notional_usd, got {}",
        c2.open_notional_usd()
    );
}

struct DrainPort {
    sim: SimVenuePort,
    fault: &'static str,
    armed: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl VenuePort for DrainPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        if self.fault == "book" && self.armed.load(std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!("synthetic HTTP 429");
        }
        self.sim.fetch_book(now).await
    }
    async fn fetch_account(
        &self,
        now: u64,
    ) -> Result<crate::runtime::venue_port::VenueAccountState> {
        self.sim.fetch_account(now).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    async fn cancel_order(&self, id: &str, oid: Option<&str>) -> Result<()> {
        self.sim.cancel_order(id, oid).await?;
        if matches!(self.fault, "cancel" | "prior_cancel") {
            anyhow::bail!("synthetic HTTP 429");
        }
        Ok(())
    }
    async fn query_order_terminal(
        &self,
        id: &str,
        oid: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        let term = self.sim.query_order_terminal(id, oid).await?;
        if self.fault == "query" {
            anyhow::bail!("synthetic HTTP 429");
        }
        if self.fault == "contradictory" {
            let mut bad = term.expect("cancel terminal");
            bad.client_order_id.push_str("-wrong");
            bad.reason = Some("synthetic HTTP 429".into());
            return Ok(Some(bad));
        }
        Ok(term)
    }
}

#[tokio::test]
async fn passive_shutdown_latches_shared_fence_before_retry_or_hedge() -> Result<()> {
    use crate::strategy::pair_basis::ShutdownBudget;
    for fault in [
        "expired",
        "primary",
        "cancel",
        "prior_cancel",
        "contradictory",
        "query",
        "hedge",
        "book",
        "submit",
        "reject",
        "normal",
    ] {
        let (template, p, h) = mk_nb_slot("nb_guard", "NVDA", None);
        let cfg = template.config().clone();
        let port = |sim| DrainPort {
            sim,
            fault,
            armed: false.into(),
        };
        let mut c =
            PairBasisCoordinator::new(cfg, port(p.clone()), port(h.clone()), 1_000., 20_370, None)?;
        p.set_position(Decimal::new(2, 1));
        h.set_position(Decimal::new(-2, 1));
        c.reconcile_from_venues(T0).await?;
        p.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ONE,
        });
        p.set_book(test_support::test_book_sz(
            T0 + 100,
            "100.10",
            "50",
            "100.14",
            "50",
        ));
        h.set_book(test_support::test_book_sz(
            T0 + 100,
            "100.00",
            "50",
            "100.02",
            "50",
        ));
        c.step_live(
            &VirtualClock::new(T0 + 150),
            |_, _, ts| Some(FxQuote::new(1., 1., ts)),
            |_| None,
        )
        .await?;
        assert!(c.has_active_passive_exit(), "{fault}");
        c.hedge_port()
            .armed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if fault == "prior_cancel" {
            let err = c
                .step_active_passive_exit_inner(
                    &|| T0 + 230,
                    &|| 0,
                    Some("alo_wait_expired"),
                    None,
                    None,
                )
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains("429"));
            assert!(c.is_halted() && c.has_active_passive_exit());
            assert_eq!(p.cancel_calls(), 1);
            assert_eq!(p.terminal_queries(), 0);
            let mut sibling_budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), 38);
            c.inherit_passive_limits(&mut sibling_budget);
            assert!(sibling_budget.is_rate_limited(VenueKind::Arcus));
            assert!(!sibling_budget.is_rate_limited(VenueKind::Hyperliquid));
        }
        let now = ShutdownBudget::mono_now();
        let mut budget = ShutdownBudget::for_portfolio(now, 38);
        match fault {
            "primary" => budget.rate_limited(VenueKind::Arcus),
            "hedge" => budget.rate_limited(VenueKind::Hyperliquid),
            "submit" => h.push_outcome(SimOrderOutcome::SubmitError("synthetic HTTP 429".into())),
            "reject" => h.push_outcome(SimOrderOutcome::Reject("synthetic HTTP 429".into())),
            _ => (),
        }
        let until = if fault == "expired" {
            now
        } else {
            now + Duration::from_secs(2)
        };
        let out = c
            .drain_active_passive_exit_for_shutdown_in(&|| T0 + 250, until, &mut budget)
            .await;
        assert_eq!(
            p.cancel_calls(),
            usize::from(!matches!(fault, "expired" | "primary")),
            "{fault}"
        );
        assert_eq!(
            p.terminal_queries(),
            usize::from(!matches!(
                fault,
                "expired" | "primary" | "prior_cancel" | "cancel"
            )),
            "{fault}"
        );
        assert_eq!(p.submitted_orders().len(), 1, "{fault}");
        assert_eq!(
            h.submitted_orders().len(),
            usize::from(matches!(fault, "submit" | "reject" | "normal")),
            "{fault}"
        );
        assert_eq!(
            budget.is_rate_limited(VenueKind::Arcus),
            matches!(
                fault,
                "primary" | "prior_cancel" | "cancel" | "contradictory" | "query"
            ),
            "{fault}"
        );
        assert_eq!(
            budget.is_rate_limited(VenueKind::TradeXyz),
            matches!(fault, "hedge" | "book" | "submit" | "reject"),
            "{fault}"
        );
        if fault == "normal" {
            assert!(matches!(
                out?,
                Some(PairStepOutcome::PairedExecuted { kind: "exit", .. })
            ));
            assert!(!c.is_halted() && !c.core().in_flight());
        } else {
            assert!(out.is_err() && c.is_halted(), "{fault}");
            let primary_unknown = matches!(
                fault,
                "expired" | "primary" | "prior_cancel" | "cancel" | "contradictory" | "query"
            );
            assert_eq!(c.has_active_passive_exit(), primary_unknown, "{fault}");
            if primary_unknown {
                assert!(c.core().in_flight());
            }
            assert_eq!(h.position(), Decimal::new(-2, 1));
        }
    }
    Ok(())
}
