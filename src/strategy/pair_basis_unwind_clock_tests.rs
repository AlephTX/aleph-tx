//! Regressions for `review-89cead49` and Carbon R1 follow-up:
//! 1. Post-fetch unwind clock sampling via `decision_now` (both pre-execution FX-callback clock
//!    advance AND in-`fetch_book` clock advance during `fetch_fresh_leg_book_for_unwind`), while
//!    genuine future receipts stay rejected.
//! 2. Separation of strict quote trustworthiness from the post-trade refresh watermark, PLUS
//!    `LegQuoteState::traded_pin` for future-skewed traded unwind books so re-polled duplicates /
//!    conflicts cannot reset `valid_receipt_ms` or bypass refresh / toxicity / book-age guards,
//!    without poisoning subsequent lower clean `source_ms` frames.
//! 3. Same-millisecond `hedge_mid_history` extrema preservation in `BasisCoreEngine`.

use super::*;
use crate::daily_loss::DailyLossGuard;
use crate::runtime::venue_port::VenuePort;
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreEngine, BasisMarketContext,
    BasisToxicityGuardConfig,
};
use crate::strategy::pair_basis::test_support::{HookedPort, SimPortDelegate};
use aleph_domain::VirtualClock;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};

/// Wrapper `VenuePort` that advances `VirtualClock` INSIDE `fetch_book` during
/// `fetch_fresh_leg_book_for_unwind`, directly verifying post-fetch clock re-sampling.
#[derive(Clone)]
struct ClockAdvancingPortInner {
    inner: SimVenuePort,
    clock: VirtualClock,
    on_next_fetch: Arc<Mutex<Option<(u64, NormalizedLegBook)>>>,
}

type ClockAdvancingPort = HookedPort<ClockAdvancingPortInner>;

impl ClockAdvancingPort {
    fn new(inner: SimVenuePort, clock: VirtualClock) -> Self {
        HookedPort(ClockAdvancingPortInner {
            inner,
            clock,
            on_next_fetch: Arc::new(Mutex::new(None)),
        })
    }

    fn arm_next_fetch(&self, new_clock_ms: u64, book: NormalizedLegBook) {
        *self.on_next_fetch.lock().unwrap() = Some((new_clock_ms, book));
    }
}

#[async_trait]
impl SimPortDelegate for ClockAdvancingPortInner {
    fn sim(&self) -> &SimVenuePort {
        &self.inner
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        if let Some((new_ms, book)) = self.on_next_fetch.lock().unwrap().take() {
            self.clock.set_ms(new_ms);
            self.inner.set_book(book.clone());
            return Ok(book);
        }
        self.inner.fetch_book(now_ms).await
    }
}

fn step_label(out: PairStepOutcome) -> String {
    match out {
        PairStepOutcome::Hold { reason } => reason,
        PairStepOutcome::PairedExecuted { kind, .. } => kind.to_owned(),
        other => format!("unexpected:{other:?}"),
    }
}

fn mk_nvda_cfg(first: LegRole, persist_ms: u64, skew: u64, refresh_lock: bool) -> PairBasisConfig {
    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, 0);
    let mut cfg = mk_cfg(a, b, false);
    cfg.first_leg_override = Some(first);
    cfg.persist_ms = persist_ms;
    cfg.max_venue_clock_skew_ms = skew;
    cfg.post_trade_refresh_lock = refresh_lock;
    cfg.orphan_unwind_cooldown_ms = 30_000;
    cfg.max_order_usd = 50.0;
    cfg
}

fn unwind_book_for(hedge: bool, rx_ms: u64) -> NormalizedLegBook {
    if hedge {
        book(rx_ms, "100.01", "100.03")
    } else {
        book(rx_ms, "100.09", "100.11")
    }
}

async fn open_sim_pair(
    cfg: PairBasisConfig,
    fast_age_ms: Option<u64>,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let hedge = cfg.first_leg_override == Some(LegRole::Primary);
    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    if let Some(age) = fast_age_ms {
        (if hedge { &h } else { &p }).set_fast_book_max_age_ms(Some(age));
    }
    let persist_ms = cfg.persist_ms;
    let mut c = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    let ticks: &[u64] = if persist_ms > 0 {
        &[0, persist_ms]
    } else {
        &[0]
    };
    for &dt in ticks {
        p.set_book(book(T0 + dt, "99.98", "100.00"));
        h.set_book(book(T0 + dt, "100.20", "100.22"));
        c.step_live(
            &VirtualClock::new(T0 + dt),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    }
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 2);
    (c, p, h)
}

#[tokio::test]
async fn unwind_invalid_source_still_advances_traded_refresh_watermark() {
    for first in [LegRole::Primary, LegRole::Hedge] {
        for skew in [250_u64, 5_000] {
            for mode in [
                "unchanged_future",
                "repoll_dup_future",
                "repoll_conflict_future",
                "unchanged_valid",
                "old_source_before",
                "old_source_equal",
                "old_source_after",
                "valid_new",
                "future_then_new",
            ] {
                let cfg = mk_nvda_cfg(first, 250, skew, true);
                let slip = cfg.orphan_unwind_slippage_bps;
                let (mut c, p, h) = open_sim_pair(cfg, Some(5_000)).await;
                let hedge = first == LegRole::Primary;
                let rec = if hedge { &h } else { &p };
                let count = || p.submitted_orders().len() + h.submitted_orders().len();

                let pa = book(T0 + 400, "100.10", "100.12");
                let ha = book(T0 + 400, "100.00", "100.02");
                p.set_book(pa.clone());
                h.set_book(ha.clone());
                rec.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                rec.push_outcome(SimOrderOutcome::FillFull);
                let mut b = unwind_book_for(hedge, T0 + 500);
                b.source_ms = match mode {
                    "unchanged_future"
                    | "repoll_dup_future"
                    | "repoll_conflict_future"
                    | "future_then_new" => T0 + 650 + skew,
                    "unchanged_valid" | "valid_new" => T0 + 490,
                    _ => T0 - 20_000,
                };
                let before = rec.book_queries();
                let first_port = if hedge { &p } else { &h };
                let rec_c = rec.clone();
                let b_c = b.clone();
                first_port.on_next_submit(move || rec_c.set_book(b_c));
                let exit = c
                    .step_live(
                        &VirtualClock::new(T0 + 500),
                        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                        |_| None,
                    )
                    .await
                    .unwrap();
                assert_eq!(before + 1, rec.book_queries());
                assert!(matches!(
                    exit,
                    PairStepOutcome::PairedExecuted {
                        kind: "exit",
                        orphan_unwound,
                        residual,
                        ..
                    } if orphan_unwound > Decimal::ZERO && residual.is_zero()
                ));
                assert!(p.position().is_zero() && h.position().is_zero() && count() == 5);
                let used = rec.submitted_orders().pop().unwrap();
                let prev_a = if hedge { ha } else { pa };
                assert!(used.reduce_only);
                assert_eq!(
                    used.limit_price,
                    protective_unwind_price(&b, used.is_buy, slip).unwrap()
                );
                assert_ne!(
                    used.limit_price,
                    protective_unwind_price(&prev_a, used.is_buy, slip).unwrap()
                );

                let mut steps = Vec::new();
                for dt in [700, 950] {
                    let mut q = b.clone();
                    match mode {
                        "unchanged_valid" | "unchanged_future" => {}
                        "repoll_dup_future" => q.receipt_ms = T0 + dt,
                        "repoll_conflict_future" => {
                            q.bid_sz += Decimal::ONE;
                            q.receipt_ms = T0 + dt;
                        }
                        "old_source_before" | "old_source_equal" | "old_source_after" => {
                            q.source_ms = T0 + 450;
                            q.receipt_ms = T0
                                + match mode {
                                    "old_source_before" => 450,
                                    "old_source_equal" => 500,
                                    _ => 600,
                                };
                        }
                        _ => {
                            q.source_ms = T0 + 650;
                            q.receipt_ms = T0 + 700;
                        }
                    }
                    if hedge {
                        p.set_book(book(T0 + dt, "99.78", "99.80"));
                        h.set_book(q);
                    } else {
                        h.set_book(book(T0 + dt, "100.32", "100.34"));
                        p.set_book(q);
                    }
                    let out = c
                        .step_live(
                            &VirtualClock::new(T0 + dt),
                            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                            |_| None,
                        )
                        .await
                        .unwrap();
                    steps.push(step_label(out));
                }
                let conflict_reason = if hedge {
                    "hedge_book_same_ms_conflict"
                } else {
                    "primary_book_same_ms_conflict"
                };
                if matches!(mode, "old_source_after" | "valid_new" | "future_then_new") {
                    assert_eq!(
                        steps,
                        ["persistence_arming", "enter"],
                        "{first:?}/{skew}/{mode}"
                    );
                    assert_eq!(count(), 7);
                    assert!(!p.position().is_zero());
                } else {
                    if mode == "repoll_conflict_future" {
                        assert_eq!(steps, [conflict_reason; 2], "{first:?}/{skew}/{mode}");
                    } else if hedge && mode == "old_source_before" {
                        assert_eq!(
                            steps, ["hedge_valuation_unverified"; 2],
                            "{first:?}/{skew}/{mode}"
                        );
                    } else if mode == "unchanged_future" {
                        let exp = if hedge {
                            "invalid_hedge_source_time"
                        } else {
                            "invalid_primary_source_time"
                        };
                        assert_eq!(steps, [exp; 2], "{first:?}/{skew}/{mode}");
                    } else if hedge && mode == "old_source_equal" {
                        assert!(
                            steps.iter().all(|s| matches!(
                                s.as_str(),
                                "awaiting_post_trade_refresh" | "hedge_valuation_unverified"
                            )),
                            "{first:?}/{skew}/{mode} steps={steps:?}"
                        );
                    } else {
                        assert_eq!(
                            steps, ["awaiting_post_trade_refresh"; 2],
                            "{first:?}/{skew}/{mode}"
                        );
                    }
                    assert_eq!(count(), 5);
                    assert!(p.position().is_zero() && h.position().is_zero());
                }
            }
        }
    }
}

#[tokio::test]
async fn unwind_resamples_injected_clock_after_book_fetch() {
    for first in [LegRole::Primary, LegRole::Hedge] {
        for lag in [0_u64, 1, 10] {
            for mode in [
                "same_frame",
                "repoll_dup",
                "regressed_src",
                "new_frame",
                "genuine_future_rx",
            ] {
                let cfg = mk_nvda_cfg(first, 250, 250, true);
                let slip = cfg.orphan_unwind_slippage_bps;
                let (mut c, p, h) = open_sim_pair(cfg, Some(5_000)).await;
                let hedge = first == LegRole::Primary;
                let rec = if hedge { &h } else { &p };
                let count = || p.submitted_orders().len() + h.submitted_orders().len();

                p.set_book(book(T0 + 400, "100.10", "100.12"));
                h.set_book(book(T0 + 400, "100.00", "100.02"));
                rec.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                rec.push_outcome(SimOrderOutcome::FillFull);
                let mut b = unwind_book_for(
                    hedge,
                    if mode == "genuine_future_rx" {
                        T0 + 5_000
                    } else {
                        T0 + 500 + lag
                    },
                );
                b.source_ms = T0 + 490;
                let clock = VirtualClock::new(T0 + 500);
                let before = rec.book_queries();
                let first_port = if hedge { &p } else { &h };
                let clk_c = clock.clone();
                let rec_c = rec.clone();
                let b_c = b.clone();
                first_port.on_next_submit(move || {
                    clk_c.set_ms(T0 + 500 + lag);
                    rec_c.set_book(b_c);
                });
                let exit = c
                    .step_live(
                        &clock,
                        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                        |_| None,
                    )
                    .await
                    .unwrap();
                assert_eq!(before + 1, rec.book_queries());
                assert!(matches!(
                    exit,
                    PairStepOutcome::PairedExecuted {
                        kind: "exit",
                        orphan_unwound,
                        residual,
                        ..
                    } if orphan_unwound > Decimal::ZERO && residual.is_zero()
                ));
                assert!(p.position().is_zero() && h.position().is_zero() && count() == 5);
                let used = rec.submitted_orders().pop().unwrap();
                assert_eq!(
                    used.limit_price,
                    protective_unwind_price(&b, used.is_buy, slip).unwrap()
                );

                let mut steps = Vec::new();
                for dt in [700, 950] {
                    let mut q = b.clone();
                    match mode {
                        "same_frame" => {}
                        "repoll_dup" => q.receipt_ms = T0 + dt,
                        "regressed_src" => {
                            q.source_ms = T0 + 450;
                            q.receipt_ms = T0 + dt;
                        }
                        _ => {
                            q.source_ms = T0 + 650;
                            q.receipt_ms = T0 + 700;
                        }
                    }
                    clock.set_ms(T0 + dt);
                    if hedge {
                        p.set_book(book(T0 + dt, "99.78", "99.80"));
                        h.set_book(q);
                    } else {
                        h.set_book(book(T0 + dt, "100.32", "100.34"));
                        p.set_book(q);
                    }
                    let out = c
                        .step_live(
                            &clock,
                            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                            |_| None,
                        )
                        .await
                        .unwrap();
                    steps.push(step_label(out));
                }
                let regressed_reason = if hedge {
                    "hedge_book_time_regressed"
                } else {
                    "primary_book_time_regressed"
                };
                match mode {
                    "same_frame" | "repoll_dup" => {
                        assert_eq!(
                            steps,
                            vec![
                                "awaiting_post_trade_refresh".to_owned(),
                                "awaiting_post_trade_refresh".to_owned(),
                            ],
                            "first={first:?} lag={lag} mode={mode}"
                        );
                        assert_eq!(count(), 5);
                    }
                    "regressed_src" => {
                        assert_eq!(
                            steps,
                            vec![regressed_reason.to_owned(), regressed_reason.to_owned()],
                            "first={first:?} lag={lag} mode={mode}"
                        );
                        assert_eq!(count(), 5);
                    }
                    _ => {
                        assert_eq!(
                            steps,
                            vec!["persistence_arming".to_owned(), "enter".to_owned()],
                            "first={first:?} lag={lag} mode={mode}"
                        );
                        assert_eq!(count(), 7);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn unwind_resamples_clock_that_advances_during_fetch_book() {
    for first in [LegRole::Primary, LegRole::Hedge] {
        for lag in [1_u64, 10] {
            for mode in ["repoll_dup", "regressed_src", "new_frame"] {
                let cfg = mk_nvda_cfg(first, 250, 250, true);
                let clock = VirtualClock::new(T0);
                let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
                let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
                let p = ClockAdvancingPort::new(p_sim.clone(), clock.clone());
                let h = ClockAdvancingPort::new(h_sim.clone(), clock.clone());
                let hedge = first == LegRole::Primary;
                let (rec_port, rec_sim) = if hedge { (&h, &h_sim) } else { (&p, &p_sim) };
                let mut c = PairBasisCoordinator::new(
                    cfg,
                    p.clone(),
                    h.clone(),
                    1_000.0,
                    utc_day_from_ms(T0),
                    None,
                )
                .unwrap();
                let count = || p_sim.submitted_orders().len() + h_sim.submitted_orders().len();
                for dt in [0, 250] {
                    clock.set_ms(T0 + dt);
                    p_sim.set_book(book(T0 + dt, "99.98", "100.00"));
                    h_sim.set_book(book(T0 + dt, "100.20", "100.22"));
                    c.step_live(
                        &clock,
                        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                        |_| None,
                    )
                    .await
                    .unwrap();
                }
                assert_eq!(count(), 2);

                clock.set_ms(T0 + 500);
                p_sim.set_book(book(T0 + 400, "100.10", "100.12"));
                h_sim.set_book(book(T0 + 400, "100.00", "100.02"));
                rec_sim.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                rec_sim.push_outcome(SimOrderOutcome::FillFull);
                let mut b = unwind_book_for(hedge, T0 + 500 + lag);
                b.source_ms = T0 + 490;
                // Arm ONLY inside fx callback (after initial fetch_both_books) so the clock stays
                // T0+500 through fetch_ms and advances to T0+500+lag DURING unwind fetch_book().
                let rec_arm = rec_port.clone();
                let b_arm = b.clone();
                let mut armed = false;
                let exit = c
                    .step_live(
                        &clock,
                        |_, _, ts| {
                            if !std::mem::replace(&mut armed, true) {
                                rec_arm.arm_next_fetch(T0 + 500 + lag, b_arm.clone());
                            }
                            Some(FxQuote::new(1.0, 1.0, ts))
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    exit,
                    PairStepOutcome::PairedExecuted {
                        kind: "exit",
                        orphan_unwound,
                        residual,
                        ..
                    } if orphan_unwound > Decimal::ZERO && residual.is_zero()
                ));
                assert!(p_sim.position().is_zero() && h_sim.position().is_zero() && count() == 5);

                let mut steps = Vec::new();
                for dt in [700, 950] {
                    let mut q = b.clone();
                    match mode {
                        "repoll_dup" => q.receipt_ms = T0 + dt,
                        "regressed_src" => {
                            q.source_ms = T0 + 450;
                            q.receipt_ms = T0 + dt;
                        }
                        _ => {
                            q.source_ms = T0 + 650;
                            q.receipt_ms = T0 + 700;
                        }
                    }
                    clock.set_ms(T0 + dt);
                    if hedge {
                        p_sim.set_book(book(T0 + dt, "99.78", "99.80"));
                        h_sim.set_book(q);
                    } else {
                        h_sim.set_book(book(T0 + dt, "100.32", "100.34"));
                        p_sim.set_book(q);
                    }
                    let out = c
                        .step_live(
                            &clock,
                            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                            |_| None,
                        )
                        .await
                        .unwrap();
                    steps.push(step_label(out));
                }
                let regressed_reason = if hedge {
                    "hedge_book_time_regressed"
                } else {
                    "primary_book_time_regressed"
                };
                match mode {
                    "repoll_dup" => {
                        assert_eq!(
                            steps,
                            vec![
                                "awaiting_post_trade_refresh".to_owned(),
                                "awaiting_post_trade_refresh".to_owned(),
                            ],
                            "first={first:?} lag={lag} mode={mode}"
                        );
                        assert_eq!(count(), 5);
                    }
                    "regressed_src" => {
                        assert_eq!(
                            steps,
                            vec![regressed_reason.to_owned(), regressed_reason.to_owned()],
                            "first={first:?} lag={lag} mode={mode}"
                        );
                        assert_eq!(count(), 5);
                    }
                    _ => {
                        assert_eq!(
                            steps,
                            vec!["persistence_arming".to_owned(), "enter".to_owned()],
                            "first={first:?} lag={lag} mode={mode}"
                        );
                        assert_eq!(count(), 7);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn unwind_pinned_future_source_cannot_renew_toxicity_or_book_age() {
    for (first, gap_ms, expect_reason) in [
        (LegRole::Primary, 3_100_u64, "toxicity_stale_entry_hedge"),
        (LegRole::Primary, 5_100_u64, "stale_hedge_book"),
        (LegRole::Hedge, 3_100_u64, "toxicity_stale_entry_primary"),
        (LegRole::Hedge, 5_100_u64, "stale_primary_book"),
    ] {
        let mut cfg = mk_nvda_cfg(first, 0, 5_000, false);
        cfg.max_book_age_ms = 5_000;
        cfg.toxicity_guard = BasisToxicityGuardConfig {
            enabled: true,
            max_entry_primary_age_ms: 2_000,
            max_entry_hedge_age_ms: 2_000,
            ..BasisToxicityGuardConfig::default()
        };
        let (mut c, p, h) = open_sim_pair(cfg, Some(5_000)).await;
        let hedge = first == LegRole::Primary;
        let rec = if hedge { &h } else { &p };

        p.set_book(book(T0 + 400, "100.10", "100.12"));
        h.set_book(book(T0 + 400, "100.00", "100.02"));
        rec.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
        rec.push_outcome(SimOrderOutcome::FillFull);
        let mut b = unwind_book_for(hedge, T0 + 500);
        b.source_ms = T0 + 6_000; // future-skewed past 5_000ms at unwind (T0+500)
        let first_port = if hedge { &p } else { &h };
        let rec_c = rec.clone();
        let b_c = b.clone();
        first_port.on_next_submit(move || rec_c.set_book(b_c));
        c.step_live(
            &VirtualClock::new(T0 + 500),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
        assert!(p.position().is_zero() && h.position().is_zero());

        let t_later = T0 + 500 + gap_ms;
        let mut q = b.clone();
        q.receipt_ms = t_later;
        if hedge {
            p.set_book(book(t_later, "99.78", "99.80"));
            h.set_book(q);
        } else {
            h.set_book(book(t_later, "100.32", "100.34"));
            p.set_book(q);
        }
        let next = step_label(
            c.step_live(
                &VirtualClock::new(t_later),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap(),
        );
        assert_eq!(next, expect_reason, "first={first:?} gap_ms={gap_ms}");
        assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 5);
    }
}

#[tokio::test]
async fn same_ms_hedge_jump_history_preserves_valid_extrema() {
    for mode in [
        "normal",
        "flash_at_unwind",
        "regressed_at_unwind",
        "flash_at_decision",
    ] {
        let mut cfg = mk_nvda_cfg(LegRole::Primary, 0, 5_000, true);
        cfg.toxicity_guard = BasisToxicityGuardConfig {
            enabled: true,
            jump_window_ms: 2_000,
            max_hedge_abs_move_bps: 30.0,
            ..BasisToxicityGuardConfig::default()
        };
        let (mut c, p, h) = open_sim_pair(cfg, None).await;
        let count = || p.submitted_orders().len() + h.submitted_orders().len();

        p.set_book(book(T0 + 400, "100.10", "100.12"));
        h.set_book(if mode == "flash_at_decision" {
            book(T0 + 400, "99.40", "99.42")
        } else {
            book(T0 + 400, "100.00", "100.02")
        });
        h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
        h.push_outcome(SimOrderOutcome::FillFull);
        let mut b = if mode.ends_with("_unwind") {
            book(T0 + 500, "100.80", "100.82")
        } else {
            book(T0 + 500, "100.20", "100.22")
        };
        b.source_ms = T0
            + if mode.starts_with("regressed") {
                300
            } else {
                490
            };
        let out = c
            .step_live(
                &VirtualClock::new(T0 + 500),
                |_, _, ts| {
                    h.set_book(b.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                orphan_unwound,
                ..
            } if orphan_unwound > Decimal::ZERO
        ));
        assert!(p.position().is_zero() && h.position().is_zero() && count() == 5);

        p.set_book(book(T0 + 600, "99.98", "100.00"));
        h.set_book(book(T0 + 600, "100.20", "100.22"));
        let next = step_label(
            c.step_live(
                &VirtualClock::new(T0 + 600),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap(),
        );
        if mode.starts_with("flash_") {
            assert_eq!(next, "toxicity_hedge_jump_velocity", "mode={mode}");
            assert_eq!(count(), 5, "mode={mode}");
        } else {
            assert_eq!(next, "enter", "mode={mode}");
            assert_eq!(count(), 7, "mode={mode}");
        }
    }
}

#[test]
fn record_hedge_mid_sample_dedups_equal_and_retains_same_ms_envelope() {
    let mut pair_cfg = mk_nvda_cfg(LegRole::Primary, 0, 5_000, false);
    pair_cfg.entry_bp = 5.0;
    pair_cfg.primary.taker_fee_bps = 1.0;
    pair_cfg.hedge.taker_fee_bps = 1.0;
    pair_cfg.toxicity_guard = BasisToxicityGuardConfig {
        enabled: true,
        jump_window_ms: 1_000,
        max_hedge_abs_move_bps: 30.0,
        ..BasisToxicityGuardConfig::default()
    };
    let cfg = pair_cfg.to_basis_core_config();
    let constraints = pair_cfg.to_leg_constraints().unwrap();
    let daily_loss = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_from_ms(T0)).unwrap();

    let mut eng = BasisCoreEngine::new(cfg.clone(), constraints).unwrap();
    eng.record_hedge_mid_sample(T0, 100.21);
    eng.record_hedge_mid_sample(T0, 100.21);
    let act = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: T0,
            primary: &book(T0, "99.98", "100.00"),
            hedge: &book(T0, "100.20", "100.22"),
            daily_loss: &daily_loss,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext::default(),
    );
    assert!(matches!(act, BasisCoreAction::EnterPairIoc { .. }));

    let mut eng2 = BasisCoreEngine::new(cfg, constraints).unwrap();
    eng2.record_hedge_mid_sample(T0, 100.21);
    eng2.record_hedge_mid_sample(T0, 99.41);
    eng2.record_hedge_mid_sample(T0, 100.21);
    let blocked = eng2.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: T0 + 200,
            primary: &book(T0 + 200, "99.98", "100.00"),
            hedge: &book(T0 + 200, "100.20", "100.22"),
            daily_loss: &daily_loss,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext::default(),
    );
    assert_eq!(
        blocked,
        BasisCoreAction::Hold {
            reason: "toxicity_hedge_jump_velocity"
        }
    );

    let resumed = eng2.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: T0 + 1_100,
            primary: &book(T0 + 1_100, "99.98", "100.00"),
            hedge: &book(T0 + 1_100, "100.20", "100.22"),
            daily_loss: &daily_loss,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext::default(),
    );
    assert!(matches!(resumed, BasisCoreAction::EnterPairIoc { .. }));
}
