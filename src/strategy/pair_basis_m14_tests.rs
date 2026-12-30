//! Milestone 14 (Pillar 14B) tests: crash/restart persistence for `incomplete_cash_cycles` and
//! active UTC-day `intra_window_unpriced_reserve_usd` latches across single-pair and portfolio
//! coordinators, overflow `f64::INFINITY` round-trip, UTC rollover, symlink/corruption/backward
//! clock fail-closed rejection, and non-panicking mid-session persistence failure latching.

use crate::daily_loss::utc_day_from_ms;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::pair_basis_portfolio::run_guarded_portfolio_loop;
use crate::runtime::pair_basis_runner::{PairBasisRunOptions, run_guarded_pair_loop_with_clock};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairStepOutcome,
};
use aleph_domain::{Clock, SystemClock, VirtualClock};
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::path::{Path, PathBuf};
use std::str::FromStr;

const T0: u64 = 1_750_000_000_000;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    let b = dec(bid);
    let a = dec(ask);
    NormalizedLegBook {
        bid_px: b,
        bid_sz: dec("50"),
        ask_px: a,
        ask_sz: dec("50"),
        bids: vec![(b, dec("50"))],
        asks: vec![(a, dec("50"))],
        source_ms: ts,
        receipt_ms: ts,
    }
}

fn m14_cfg(pair_id: &str, max_incomplete_cash_cycles: u64, daily_loss_pct: f64) -> PairBasisConfig {
    let mut primary = test_spec(VenueKind::TradeXyz, "xyz:NVDA");
    primary.step_size = dec("0.01");
    primary.min_order_size = dec("0.01");
    primary.min_order_notional_usd = 10.0;
    primary.settlement_currency = Some("USDC".to_owned());
    primary.taker_fee_bps = 10.0;
    let mut hedge = test_spec(VenueKind::Entropy, "io:NVDA");
    hedge.step_size = dec("0.01");
    hedge.min_order_size = dec("0.01");
    hedge.min_order_notional_usd = 10.0;
    hedge.settlement_currency = Some("USDC".to_owned());
    hedge.taker_fee_bps = 10.0;
    let mut cfg = test_cfg(pair_id, primary, hedge);
    cfg.dry_run = false;
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 0.0;
    cfg.clip_usd = 100.0;
    cfg.max_order_usd = 100.0;
    cfg.max_notional_usd = 150.0;
    cfg.max_total_notional_usd = 300.0;
    cfg.slippage_bps = 25.0;
    cfg.orphan_unwind_slippage_bps = 25.0;
    cfg.daily_loss_limit_pct = daily_loss_pct;
    cfg.max_incomplete_cash_cycles = max_incomplete_cash_cycles;
    cfg.toxicity_guard.enabled = false;
    cfg.leg2_liquidity_guard.enabled = false;
    cfg
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pb-m14-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct StripVwapPort {
    inner: SimVenuePort,
    strip_fill_price: bool,
}

impl StripVwapPort {
    fn new(inner: SimVenuePort, strip_fill_price: bool) -> Self {
        Self {
            inner,
            strip_fill_price,
        }
    }
}

#[async_trait]
impl VenuePort for StripVwapPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.inner.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        self.inner.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let mut res = self.inner.submit_order(req).await?;
        if self.strip_fill_price {
            res.avg_fill_price = None;
            if res.exchange_order_id.is_none() {
                res.exchange_order_id = Some("sim-strip-oid".to_owned());
            }
        }
        Ok(res)
    }
    async fn cancel_order(&self, id: &str, oid: Option<&str>) -> Result<()> {
        self.inner.cancel_order(id, oid).await
    }
    async fn query_order_terminal(
        &self,
        cid: &str,
        oid: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.inner.query_order_terminal(cid, oid).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.inner.cancel_all().await
    }
    async fn resolve_order_fill_vwap(&self, _oid: &str, _qty: Decimal) -> Option<Decimal> {
        None
    }
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn fx_none(_: &str, _: &str, _: u64) -> Option<FxQuote> {
    None
}

#[tokio::test]
async fn cash_guard_persists_incomplete_cycles_and_reserve_across_same_day_restart() {
    let dir = tmp_dir("same-day");
    let guard_path = dir.join("m14_same_day.cash_guard.json");
    let clock = VirtualClock::new(T0);
    let today = utc_day_from_ms(T0);

    // Session 1: suffer 2 unpriced cycles (entry + exit) reaching max_incomplete_cash_cycles = 2,
    // then crash BEFORE periodic reconcile.
    let cfg = m14_cfg("m14_same_day", 2, 0.25);
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    p_sim.set_book(mk_book(T0, "99.38", "99.40"));
    h_sim.set_book(mk_book(T0, "100.00", "100.02"));
    for _ in 0..2 {
        p_sim.push_outcome(SimOrderOutcome::FillFull);
        h_sim.push_outcome(SimOrderOutcome::FillFull);
    }
    let mut coord1 = PairBasisCoordinator::new(
        cfg.clone(),
        StripVwapPort::new(p_sim.clone(), true),
        StripVwapPort::new(h_sim.clone(), false),
        1_000.0,
        today,
        None,
    )
    .unwrap();
    coord1
        .attach_cash_guard_path(guard_path.clone(), today)
        .unwrap();
    assert!(!guard_path.exists());

    let out1 = coord1.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert!(matches!(
        out1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    clock.advance_ms(100);
    p_sim.set_book(mk_book(T0 + 100, "100.05", "100.07"));
    h_sim.set_book(mk_book(T0 + 100, "99.98", "100.00"));
    let out2 = coord1.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert!(matches!(
        out2,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(guard_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&guard_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let saved_cum = coord1.metrics().unpriced_loss_reserve_usd;
    let saved_intra = coord1.intra_window_unpriced_reserve_usd();
    let saved_last_ms = coord1.last_unpriced_reserve_ms();
    assert_eq!(coord1.metrics().incomplete_cash_cycles, 2);
    assert!(saved_cum > 0.0 && saved_intra > 0.0 && saved_last_ms == T0 + 100);
    drop(coord1);

    // Session 2 (same UTC day): restores both incomplete_cash_cycles and intra_window reserve.
    let p_sim2 = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h_sim2 = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut coord2 = PairBasisCoordinator::new(
        cfg.clone(),
        p_sim2.clone(),
        h_sim2.clone(),
        1_000.0,
        today,
        None,
    )
    .unwrap();
    coord2
        .attach_cash_guard_path(guard_path.clone(), today)
        .unwrap();
    assert_eq!(coord2.metrics().incomplete_cash_cycles, 2);
    assert!((coord2.metrics().unpriced_loss_reserve_usd - saved_cum).abs() < 1e-12);
    assert!((coord2.intra_window_unpriced_reserve_usd() - saved_intra).abs() < 1e-12);
    assert_eq!(coord2.last_unpriced_reserve_ms(), saved_last_ms);

    // Stale startup account snapshot (observed_at_ms < saved_last_ms) MUST NOT clear reserve.
    let stale_acct = VenueAccountState {
        equity_usd: 500.0,
        available_margin_usd: 500.0,
        position_qty: Decimal::ZERO,
        open_orders_count: 0,
        is_authoritative: true,
        observed_at_ms: saved_last_ms - 1,
    };
    coord2.maybe_clear_startup_unpriced_reserve(&stale_acct, &stale_acct, T0 + 200);
    assert!((coord2.intra_window_unpriced_reserve_usd() - saved_intra).abs() < 1e-12);

    // Fresh authoritative startup accounts (observed_at_ms >= saved_last_ms) clear intra_window
    // reserve and persist that clear while keeping incomplete_cash_cycles latched at 2.
    let fresh_acct = VenueAccountState {
        observed_at_ms: saved_last_ms + 50,
        ..stale_acct
    };
    coord2.maybe_clear_startup_unpriced_reserve(&fresh_acct, &fresh_acct, T0 + 200);
    assert_eq!(coord2.intra_window_unpriced_reserve_usd(), 0.0);
    assert_eq!(coord2.metrics().incomplete_cash_cycles, 2);
    assert!(coord2.incomplete_cash_entry_blocked());

    // New entry on Session 2 is blocked by persisted incomplete_cash_cycles_limit.
    clock.set_ms(T0 + 300);
    p_sim2.set_book(mk_book(T0 + 300, "99.38", "99.40"));
    h_sim2.set_book(mk_book(T0 + 300, "100.00", "100.02"));
    let out_blocked = coord2.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert_eq!(
        out_blocked,
        PairStepOutcome::Hold {
            reason: "incomplete_cash_cycles_limit".to_owned()
        }
    );
    assert!(p_sim2.submitted_orders().is_empty());

    // Priority-0 single-leg reduction stays 100% unblocked after restart.
    p_sim2.set_position(dec("1"));
    h_sim2.set_position(Decimal::ZERO);
    p_sim2.push_outcome(SimOrderOutcome::FillFull);
    coord2.reconcile_from_venues(T0 + 400).await.unwrap();
    clock.set_ms(T0 + 450);
    p_sim2.set_book(mk_book(T0 + 450, "100.00", "100.02"));
    h_sim2.set_book(mk_book(T0 + 450, "100.00", "100.02"));
    let out_p0 = coord2.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert!(matches!(
        out_p0,
        PairStepOutcome::SingleLegReduced {
            leg: LegRole::Primary,
            filled
        } if filled == dec("1")
    ));
    drop(coord2);

    // Session 3 (same UTC day): confirms cleared intra_window == 0.0 and preserved cycles == 2.
    let mut coord3 = PairBasisCoordinator::new(
        cfg.clone(),
        SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap(),
        SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap(),
        1_000.0,
        today,
        None,
    )
    .unwrap();
    coord3
        .attach_cash_guard_path(guard_path.clone(), today)
        .unwrap();
    assert_eq!(coord3.metrics().incomplete_cash_cycles, 2);
    assert_eq!(coord3.intra_window_unpriced_reserve_usd(), 0.0);
    assert!((coord3.metrics().unpriced_loss_reserve_usd - saved_cum).abs() < 1e-12);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cash_guard_round_trips_infinity_overflow_and_rolls_over_at_utc_midnight() {
    let dir = tmp_dir("inf-roll");
    let guard_path = dir.join("m14_inf.cash_guard.json");
    let today = utc_day_from_ms(T0);
    let cfg = m14_cfg("m14_inf", 0, 0.05);

    let p1 = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h1 = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut coord1 = PairBasisCoordinator::new(cfg.clone(), p1, h1, 1_000.0, today, None).unwrap();
    coord1
        .attach_cash_guard_path(guard_path.clone(), today)
        .unwrap();
    coord1.seed_unpriced_reserve_for_test(f64::INFINITY, T0);
    let raw = read_json(&guard_path);
    assert_eq!(raw["cumulative_reserve_overflowed"], true);
    assert_eq!(raw["intra_window_reserve_overflowed"], true);
    assert_eq!(raw["unpriced_loss_reserve_usd"], 0.0);
    assert_eq!(raw["intra_window_unpriced_reserve_usd"], 0.0);
    drop(coord1);

    // Same-day restart restores INFINITY losslessly and blocks entries fail-closed.
    let p2 = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h2 = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut coord2 = PairBasisCoordinator::new(cfg.clone(), p2, h2, 1_000.0, today, None).unwrap();
    coord2
        .attach_cash_guard_path(guard_path.clone(), today)
        .unwrap();
    assert!(coord2.metrics().unpriced_loss_reserve_usd.is_infinite());
    assert!(coord2.intra_window_unpriced_reserve_usd().is_infinite());
    assert_eq!(
        coord2.incomplete_cash_or_reserve_entry_block(T0 + 50, None),
        Some("daily_loss_unpriced_reserve_breach")
    );

    // Healthy authoritative reconcile clears intra_window to 0 while retaining cumulative INFINITY.
    coord2.reconcile_from_venues(T0 + 100).await.unwrap();
    assert_eq!(coord2.intra_window_unpriced_reserve_usd(), 0.0);
    assert!(coord2.metrics().unpriced_loss_reserve_usd.is_infinite());
    let raw2 = read_json(&guard_path);
    assert_eq!(raw2["cumulative_reserve_overflowed"], true);
    assert_eq!(raw2["intra_window_reserve_overflowed"], false);
    drop(coord2);

    // Next UTC day rollover resets cleanly and anchors the new UTC day on disk.
    let next_day = today + 1;
    let p3 = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h3 = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut coord3 =
        PairBasisCoordinator::new(cfg.clone(), p3, h3, 1_000.0, next_day, None).unwrap();
    coord3
        .attach_cash_guard_path(guard_path.clone(), next_day)
        .unwrap();
    assert_eq!(coord3.metrics().incomplete_cash_cycles, 0);
    assert_eq!(coord3.metrics().unpriced_loss_reserve_usd, 0.0);
    assert_eq!(coord3.intra_window_unpriced_reserve_usd(), 0.0);
    assert_eq!(read_json(&guard_path)["utc_day"], next_day);

    // Attempting to reopen on an earlier UTC day now fails closed.
    let mut coord4 = PairBasisCoordinator::new(
        cfg.clone(),
        SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap(),
        SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap(),
        1_000.0,
        today,
        None,
    )
    .unwrap();
    assert!(
        coord4
            .attach_cash_guard_path(guard_path.clone(), today)
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cash_guard_rejects_corrupt_invalid_bounds_nonfile_symlink_and_backward_day() {
    let dir = tmp_dir("reject");
    let today = utc_day_from_ms(T0);
    let cfg = m14_cfg("m14_reject", 3, 0.25);

    let try_open = |path: PathBuf, open_day: i32| {
        let mut c = PairBasisCoordinator::new(
            cfg.clone(),
            SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap(),
            SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap(),
            1_000.0,
            open_day,
            None,
        )
        .unwrap();
        c.attach_cash_guard_path(path, open_day)
    };

    let bad_cases = [
        ("corrupt.json", "{not-json".to_owned(), today),
        (
            "neg.json",
            format!(
                r#"{{"utc_day":{today},"incomplete_cash_cycles":1,"unpriced_loss_reserve_usd":-1.0,"intra_window_unpriced_reserve_usd":0.0}}"#
            ),
            today,
        ),
        (
            "intra_gt_cum.json",
            format!(
                r#"{{"utc_day":{today},"incomplete_cash_cycles":1,"unpriced_loss_reserve_usd":5.0,"intra_window_unpriced_reserve_usd":10.0}}"#
            ),
            today,
        ),
        (
            "intra_ovf_only.json",
            format!(
                r#"{{"utc_day":{today},"incomplete_cash_cycles":1,"unpriced_loss_reserve_usd":5.0,"intra_window_unpriced_reserve_usd":0.0,"cumulative_reserve_overflowed":false,"intra_window_reserve_overflowed":true}}"#
            ),
            today,
        ),
        (
            "future_day.json",
            format!(
                r#"{{"utc_day":{},"incomplete_cash_cycles":0,"unpriced_loss_reserve_usd":0.0,"intra_window_unpriced_reserve_usd":0.0}}"#,
                today + 1
            ),
            today,
        ),
    ];
    for (name, body, open_day) in bad_cases {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        assert!(try_open(p, open_day).is_err(), "{name} must fail closed");
    }

    let dir_as_file = dir.join("dir_as_guard.json");
    std::fs::create_dir(&dir_as_file).unwrap();
    assert!(try_open(dir_as_file, today).is_err());

    #[cfg(unix)]
    {
        let target = dir.join("real.json");
        std::fs::write(
            &target,
            format!(
                r#"{{"utc_day":{today},"incomplete_cash_cycles":0,"unpriced_loss_reserve_usd":0.0,"intra_window_unpriced_reserve_usd":0.0}}"#
            ),
        )
        .unwrap();
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(try_open(link, today).is_err());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mid_session_persist_failure_and_backward_clock_latch_entries_only() {
    let dir = tmp_dir("persist-fail");
    let guard_path = dir.join("m14_fail.cash_guard.json");
    let clock = VirtualClock::new(T0);
    let today = utc_day_from_ms(T0);
    let cfg = m14_cfg("m14_fail", 10, 0.25);
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut coord = PairBasisCoordinator::new(
        cfg.clone(),
        StripVwapPort::new(p_sim.clone(), true),
        StripVwapPort::new(h_sim.clone(), false),
        1_000.0,
        today,
        None,
    )
    .unwrap();
    coord
        .attach_cash_guard_path(guard_path.clone(), today)
        .unwrap();

    // Backward clock query fails closed immediately without mutating disk.
    assert_eq!(
        coord.incomplete_cash_or_reserve_entry_block(T0 - 86_400_000, None),
        Some("cash_guard_persist_failed")
    );
    assert_eq!(coord.incomplete_cash_or_reserve_entry_block(T0, None), None);

    // Replace guard_path with a directory so mid-session persistence fails deterministically even as root.
    std::fs::create_dir(&guard_path).unwrap();
    p_sim.set_position(dec("1"));
    h_sim.set_position(Decimal::ZERO);
    p_sim.push_outcome(SimOrderOutcome::FillFull);
    coord.reconcile_from_venues(T0).await.unwrap();
    p_sim.set_book(mk_book(T0, "100.00", "100.02"));
    h_sim.set_book(mk_book(T0, "100.00", "100.02"));
    let out_p0 = coord.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert!(matches!(
        out_p0,
        PairStepOutcome::SingleLegReduced {
            leg: LegRole::Primary,
            filled
        } if filled == dec("1")
    ));

    // Persist failure latched fail-closed for new entries without panicking.
    clock.advance_ms(100);
    p_sim.set_position(Decimal::ZERO);
    h_sim.set_position(Decimal::ZERO);
    coord.reconcile_from_venues(T0 + 100).await.unwrap();
    p_sim.set_book(mk_book(T0 + 100, "99.38", "99.40"));
    h_sim.set_book(mk_book(T0 + 100, "100.00", "100.02"));
    let pre = p_sim.submitted_orders().len();
    let out_blocked = coord.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert_eq!(
        out_blocked,
        PairStepOutcome::Hold {
            reason: "cash_guard_persist_failed".to_owned()
        }
    );
    assert_eq!(p_sim.submitted_orders().len(), pre);

    // Balanced exit and P0 single-leg reduction BOTH stay 100% unblocked!
    p_sim.set_position(dec("1"));
    h_sim.set_position(dec("-1"));
    p_sim.push_outcome(SimOrderOutcome::FillFull);
    h_sim.push_outcome(SimOrderOutcome::FillFull);
    coord.reconcile_from_venues(T0 + 200).await.unwrap();
    clock.set_ms(T0 + 250);
    p_sim.set_book(mk_book(T0 + 250, "100.10", "100.12"));
    h_sim.set_book(mk_book(T0 + 250, "99.95", "99.97"));
    let out_exit = coord.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert!(matches!(
        out_exit,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));

    p_sim.set_position(dec("1"));
    h_sim.set_position(Decimal::ZERO);
    p_sim.push_outcome(SimOrderOutcome::FillFull);
    coord.reconcile_from_venues(T0 + 300).await.unwrap();
    clock.set_ms(T0 + 350);
    p_sim.set_book(mk_book(T0 + 350, "100.00", "100.02"));
    h_sim.set_book(mk_book(T0 + 350, "100.00", "100.02"));
    let out_p0_2 = coord.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert!(matches!(
        out_p0_2,
        PairStepOutcome::SingleLegReduced {
            leg: LegRole::Primary,
            filled
        } if filled == dec("1")
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn runner_and_portfolio_startup_wire_cash_guard_before_session_start() {
    // 1. Single-pair runner: corrupt cash guard rejects startup before writing SessionStart.
    let dir1 = tmp_dir("runner-corrupt");
    let cfg1 = m14_cfg("runner_corrupt", 2, 0.25);
    let guard1 = dir1.join("runner_corrupt.cash_guard.json");
    std::fs::write(&guard1, "{corrupt").unwrap();
    let opts1 = PairBasisRunOptions {
        state_dir: dir1.clone(),
        confirm_live_canary: true,
        max_duration_secs: Some(0),
        ..Default::default()
    };
    let clock = VirtualClock::new(T0);
    assert!(
        run_guarded_pair_loop_with_clock(
            cfg1.clone(),
            SimVenuePort::new(cfg1.primary.clone(), 500.0).unwrap(),
            SimVenuePort::new(cfg1.hedge.clone(), 500.0).unwrap(),
            &opts1,
            ShutdownLatch::new(),
            &clock,
            |_| None,
        )
        .await
        .is_err()
    );
    assert!(!dir1.join("runner_corrupt.journal.jsonl").exists());

    // 2. Single-pair runner: stale startup observation retains intra_window; fresh clears it
    //    while preserving incomplete_cash_cycles.
    let today = utc_day_from_ms(T0);
    std::fs::write(
        &guard1,
        format!(
            r#"{{"utc_day":{today},"incomplete_cash_cycles":2,"unpriced_loss_reserve_usd":50.0,"intra_window_unpriced_reserve_usd":50.0,"last_unpriced_reserve_ms":{}}}"#,
            T0 + 5_000
        ),
    )
    .unwrap();
    let rep_stale = run_guarded_pair_loop_with_clock(
        cfg1.clone(),
        SimVenuePort::new(cfg1.primary.clone(), 500.0).unwrap(),
        SimVenuePort::new(cfg1.hedge.clone(), 500.0).unwrap(),
        &opts1,
        ShutdownLatch::new(),
        &clock,
        |_| None,
    )
    .await
    .unwrap();
    assert!(rep_stale.clean_shutdown_verified);
    assert_eq!(rep_stale.metrics.incomplete_cash_cycles, 2);
    assert_eq!(
        read_json(&guard1)["intra_window_unpriced_reserve_usd"],
        50.0
    );

    clock.set_ms(T0 + 10_000);
    let rep_fresh = run_guarded_pair_loop_with_clock(
        cfg1.clone(),
        SimVenuePort::new(cfg1.primary.clone(), 500.0).unwrap(),
        SimVenuePort::new(cfg1.hedge.clone(), 500.0).unwrap(),
        &opts1,
        ShutdownLatch::new(),
        &clock,
        |_| None,
    )
    .await
    .unwrap();
    assert!(rep_fresh.clean_shutdown_verified);
    assert_eq!(rep_fresh.metrics.incomplete_cash_cycles, 2);
    assert_eq!(read_json(&guard1)["intra_window_unpriced_reserve_usd"], 0.0);
    assert_eq!(read_json(&guard1)["incomplete_cash_cycles"], 2);
    let _ = std::fs::remove_dir_all(&dir1);

    // 3. Portfolio runner: corrupt slot cash guard rejects startup before ANY SessionStart,
    //    and valid same-day cash guard restores incomplete_cash_cycles while fresh accounts clear
    //    intra_window_unpriced_reserve_usd.
    let dir2 = tmp_dir("port-start");
    let slot_cfg = m14_cfg("port_slot_0", 3, 0.25);
    let slot_guard = dir2.join("port_slot_0.cash_guard.json");
    std::fs::write(&slot_guard, "{corrupt").unwrap();
    let opts2 = PairBasisRunOptions {
        state_dir: dir2.clone(),
        confirm_live_canary: true,
        max_duration_secs: Some(0),
        ..Default::default()
    };
    assert!(
        run_guarded_portfolio_loop(
            "m14_port",
            200.0,
            vec![(
                slot_cfg.clone(),
                SimVenuePort::new(slot_cfg.primary.clone(), 500.0).unwrap(),
                SimVenuePort::new(slot_cfg.hedge.clone(), 500.0).unwrap(),
            )],
            &opts2,
            ShutdownLatch::new(),
            |_, _, _| None,
        )
        .await
        .is_err()
    );
    assert!(!dir2.join("port_slot_0.journal.jsonl").exists());

    let now_day = utc_day_from_ms(SystemClock.now_unix_ms());
    std::fs::write(
        &slot_guard,
        format!(
            r#"{{"utc_day":{now_day},"incomplete_cash_cycles":3,"unpriced_loss_reserve_usd":25.0,"intra_window_unpriced_reserve_usd":25.0,"last_unpriced_reserve_ms":1}}"#
        ),
    )
    .unwrap();
    let rep_port = run_guarded_portfolio_loop(
        "m14_port",
        200.0,
        vec![(
            slot_cfg.clone(),
            SimVenuePort::new(slot_cfg.primary.clone(), 500.0).unwrap(),
            SimVenuePort::new(slot_cfg.hedge.clone(), 500.0).unwrap(),
        )],
        &opts2,
        ShutdownLatch::new(),
        |_, _, _| None,
    )
    .await
    .unwrap();
    assert!(rep_port.all_clean_shutdown_verified);
    assert_eq!(rep_port.pairs[0].metrics.incomplete_cash_cycles, 3);
    assert_eq!(read_json(&slot_guard)["incomplete_cash_cycles"], 3);
    assert_eq!(
        read_json(&slot_guard)["intra_window_unpriced_reserve_usd"],
        0.0
    );
    let _ = std::fs::remove_dir_all(&dir2);
}
