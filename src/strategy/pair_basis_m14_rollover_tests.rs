//! Milestone 14 R6 regression suite closing Carbon R5 `[P1-1]` (live 24/7 UTC midnight rollover
//! & startup rollover carrying over unreconciled `23:59:58 UTC` intra-window reserves until fresh
//! `observed_at_ms >= last_unpriced_reserve_ms` accounts arrive) and `[P2-1]` (no premature
//! `.cash_guard.json` rollover mutation before sibling journal & `history.check_venue` pass).

use crate::daily_loss::utc_day_from_ms;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::pair_basis_portfolio::run_guarded_portfolio_loop;
use crate::runtime::pair_basis_runner::{PairBasisRunOptions, run_guarded_pair_loop_with_clock};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};
use crate::strategy::pair_basis::{
    FxQuote, OrderIdentityScope, PairBasisConfig, PairBasisCoordinator, PairStepOutcome,
};
use aleph_domain::{Clock, JournalNs, SystemClock, VirtualClock};
use aleph_exec::journal::ExecutionJournal;
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::path::{Path, PathBuf};
use std::str::FromStr;

// Exact UTC midnight boundary: 2025-06-16 00:00:00.000 UTC = 1_750_032_000_000 ms.
const MIDNIGHT_D1_MS: u64 = 1_750_032_000_000;
const DAY_D_PRE_MIDNIGHT_MS: u64 = MIDNIGHT_D1_MS - 5_000; // 23:59:55.000 UTC on Day D
const DAY_D1_POST_MIDNIGHT_MS: u64 = MIDNIGHT_D1_MS + 5_000; // 00:00:05.000 UTC on Day D+1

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

fn rollover_cfg(pair_id: &str, max_cycles: u64, dl_pct: f64) -> PairBasisConfig {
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
    cfg.daily_loss_limit_pct = dl_pct;
    cfg.max_incomplete_cash_cycles = max_cycles;
    cfg.toxicity_guard.enabled = false;
    cfg.leg2_liquidity_guard.enabled = false;
    cfg
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pb-m14-r6-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn fx_none(_: &str, _: &str, _: u64) -> Option<FxQuote> {
    None
}

struct StripVwapPort {
    inner: SimVenuePort,
    strip: bool,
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
        if self.strip {
            res.avg_fill_price = None;
            if res.exchange_order_id.is_none() {
                res.exchange_order_id = Some("r6-strip".to_owned());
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

#[tokio::test]
async fn live_midnight_rollover_resets_cycles_without_poisoning_next_day_disk_state() {
    let day_d = utc_day_from_ms(DAY_D_PRE_MIDNIGHT_MS);
    let day_d1 = utc_day_from_ms(DAY_D1_POST_MIDNIGHT_MS);
    assert_eq!(day_d1, day_d + 1);

    // Part 1 (Counterexample A1): 3 unpriced cycles on Day D at 23:59:55 UTC (latched at max=3),
    // then daemon stays up across midnight and reconciles at 00:00:05 UTC (Day D+1).
    let dir = tmp_dir("live-midnight");
    let guard_path = dir.join("live_roll.cash_guard.json");
    let clock = VirtualClock::new(DAY_D_PRE_MIDNIGHT_MS);
    let cfg = rollover_cfg("live_roll", 3, 0.25);
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut coord = PairBasisCoordinator::new(
        cfg.clone(),
        StripVwapPort {
            inner: p_sim.clone(),
            strip: true,
        },
        StripVwapPort {
            inner: h_sim.clone(),
            strip: false,
        },
        1_000.0,
        day_d,
        None,
    )
    .unwrap();
    coord
        .attach_cash_guard_path(guard_path.clone(), day_d)
        .unwrap();

    // Suffer 3 unpriced P0 reduces on Day D (reaching latch limit 3 with active intra_window reserve).
    for i in 0..3_u64 {
        let ts = DAY_D_PRE_MIDNIGHT_MS + i * 100;
        clock.set_ms(ts);
        p_sim.set_position(dec("1"));
        h_sim.set_position(Decimal::ZERO);
        p_sim.push_outcome(SimOrderOutcome::FillFull);
        coord.reconcile_from_venues(ts).await.unwrap();
        p_sim.set_book(mk_book(ts, "100.00", "100.02"));
        h_sim.set_book(mk_book(ts, "100.00", "100.02"));
        let out = coord.step_live(&clock, fx_none, |_| None).await.unwrap();
        assert!(matches!(out, PairStepOutcome::SingleLegReduced { .. }));
    }
    assert_eq!(coord.metrics().incomplete_cash_cycles, 3);
    assert!(coord.intra_window_unpriced_reserve_usd() > 0.0);
    assert_eq!(
        coord.incomplete_cash_or_reserve_entry_block(DAY_D_PRE_MIDNIGHT_MS + 500, None),
        Some("incomplete_cash_cycles_limit")
    );

    // Cross UTC midnight in the SAME live daemon without restarting:
    // Read-only check sees cycles rolled for Day D+1 immediately.
    assert_eq!(
        coord.incomplete_cash_or_reserve_entry_block(DAY_D1_POST_MIDNIGHT_MS, None),
        None
    );

    // Periodic reconcile at 00:00:05 UTC clears carried-over reserve AND rolls disk state to Day D+1
    // with incomplete_cash_cycles == 0 (never poisoning Day D+1 with Day D's 3!).
    p_sim.set_position(Decimal::ZERO);
    h_sim.set_position(Decimal::ZERO);
    coord
        .reconcile_from_venues(DAY_D1_POST_MIDNIGHT_MS)
        .await
        .unwrap();
    assert_eq!(coord.metrics().incomplete_cash_cycles, 0);
    assert_eq!(coord.intra_window_unpriced_reserve_usd(), 0.0);
    assert_eq!(coord.metrics().unpriced_loss_reserve_usd, 0.0);
    let disk = read_json(&guard_path);
    assert_eq!(disk["utc_day"], day_d1);
    assert_eq!(disk["incomplete_cash_cycles"], 0);
    assert_eq!(disk["unpriced_loss_reserve_usd"], 0.0);
    assert_eq!(disk["intra_window_unpriced_reserve_usd"], 0.0);

    // Entry on Day D+1 executes unblocked; counts as 1 cycle (NOT 4!).
    clock.set_ms(DAY_D1_POST_MIDNIGHT_MS + 100);
    p_sim.set_book(mk_book(DAY_D1_POST_MIDNIGHT_MS + 100, "99.38", "99.40"));
    h_sim.set_book(mk_book(DAY_D1_POST_MIDNIGHT_MS + 100, "100.00", "100.02"));
    p_sim.push_outcome(SimOrderOutcome::FillFull);
    h_sim.push_outcome(SimOrderOutcome::FillFull);
    let out_d1 = coord.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert!(matches!(
        out_d1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coord.metrics().incomplete_cash_cycles, 1);
    assert_eq!(read_json(&guard_path)["incomplete_cash_cycles"], 1);
    assert_eq!(read_json(&guard_path)["utc_day"], day_d1);

    // Part 2 (Counterexample A2): 2 cycles on Day D + 1 cycle on Day D+1 MUST record 1 on D+1 (not 3!).
    let guard_path2 = dir.join("live_roll_2plus1.cash_guard.json");
    std::fs::write(
        &guard_path2,
        format!(
            r#"{{"utc_day":{day_d},"incomplete_cash_cycles":2,"unpriced_loss_reserve_usd":10.0,"intra_window_unpriced_reserve_usd":0.0,"last_unpriced_reserve_ms":{DAY_D_PRE_MIDNIGHT_MS}}}"#
        ),
    )
    .unwrap();
    let p2 = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h2 = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut coord2 = PairBasisCoordinator::new(
        cfg.clone(),
        StripVwapPort {
            inner: p2.clone(),
            strip: true,
        },
        StripVwapPort {
            inner: h2.clone(),
            strip: false,
        },
        1_000.0,
        day_d,
        None,
    )
    .unwrap();
    coord2
        .attach_cash_guard_path(guard_path2.clone(), day_d)
        .unwrap();
    assert_eq!(coord2.metrics().incomplete_cash_cycles, 2);
    clock.set_ms(DAY_D1_POST_MIDNIGHT_MS);
    p2.set_position(dec("1"));
    h2.set_position(Decimal::ZERO);
    p2.push_outcome(SimOrderOutcome::FillFull);
    coord2
        .reconcile_from_venues(DAY_D1_POST_MIDNIGHT_MS)
        .await
        .unwrap();
    p2.set_book(mk_book(DAY_D1_POST_MIDNIGHT_MS, "100.00", "100.02"));
    h2.set_book(mk_book(DAY_D1_POST_MIDNIGHT_MS, "100.00", "100.02"));
    let _ = coord2.step_live(&clock, fx_none, |_| None).await.unwrap();
    assert_eq!(coord2.metrics().incomplete_cash_cycles, 1);
    assert_eq!(read_json(&guard_path2)["utc_day"], day_d1);
    assert_eq!(read_json(&guard_path2)["incomplete_cash_cycles"], 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn startup_midnight_rollover_preserves_unreconciled_reserve_until_post_fill_account() {
    // Counterexample B: $50 reserve booked at 23:59:58.500 UTC (Day D), crash & restart at
    // 00:00:00.200 UTC (Day D+1) with a stale 23:59:58.000 UTC account snapshot.
    let t_fill = MIDNIGHT_D1_MS - 1_500; // 23:59:58.500 UTC (Day D)
    let t_stale_acct = MIDNIGHT_D1_MS - 2_000; // 23:59:58.000 UTC < t_fill
    let t_restart = MIDNIGHT_D1_MS + 200; // 00:00:00.200 UTC (Day D+1)
    let day_d = utc_day_from_ms(t_fill);
    let day_d1 = utc_day_from_ms(t_restart);
    assert_eq!(day_d1, day_d + 1);

    let dir = tmp_dir("startup-midnight");
    let guard_path = dir.join("startup_roll.cash_guard.json");
    std::fs::write(
        &guard_path,
        format!(
            r#"{{"utc_day":{day_d},"incomplete_cash_cycles":3,"unpriced_loss_reserve_usd":90.0,"intra_window_unpriced_reserve_usd":50.0,"last_unpriced_reserve_ms":{t_fill}}}"#
        ),
    )
    .unwrap();

    // Daily loss limit 4% ($40 on $1,000) => carried-over $50 reserve MUST block entries!
    let cfg = rollover_cfg("startup_roll", 3, 0.04);
    let mut coord = PairBasisCoordinator::new(
        cfg.clone(),
        SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap(),
        SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap(),
        1_000.0,
        day_d1,
        None,
    )
    .unwrap();
    coord
        .attach_cash_guard_path(guard_path.clone(), day_d1)
        .unwrap();

    // Cycles reset to 0 for Day D+1, but unreconciled $50 intra_window reserve & timestamp carry over!
    assert_eq!(coord.metrics().incomplete_cash_cycles, 0);
    assert_eq!(coord.intra_window_unpriced_reserve_usd(), 50.0);
    assert_eq!(coord.metrics().unpriced_loss_reserve_usd, 50.0);
    assert_eq!(coord.last_unpriced_reserve_ms(), t_fill);
    let disk_after_roll = read_json(&guard_path);
    assert_eq!(disk_after_roll["utc_day"], day_d1);
    assert_eq!(disk_after_roll["incomplete_cash_cycles"], 0);
    assert_eq!(disk_after_roll["intra_window_unpriced_reserve_usd"], 50.0);
    assert_eq!(disk_after_roll["carried_over_reserve_only"], true);

    // Stale pre-fill startup account MUST NOT clear the carried-over reserve.
    let stale = VenueAccountState {
        equity_usd: 500.0,
        available_margin_usd: 500.0,
        position_qty: Decimal::ZERO,
        open_orders_count: 0,
        is_authoritative: true,
        observed_at_ms: t_stale_acct,
    };
    coord.maybe_clear_startup_unpriced_reserve(&stale, &stale, t_restart);
    assert_eq!(coord.intra_window_unpriced_reserve_usd(), 50.0);
    assert_eq!(
        coord.incomplete_cash_or_reserve_entry_block(t_restart, None),
        Some("daily_loss_unpriced_reserve_breach")
    );
    drop(coord);

    // Even across a SECOND crash & restart on Day D+1, carried-over reserve survives until fresh
    // post-fill startup accounts arrive and clear both intra_window and carried-over cumulative reserve.
    let mut coord2 = PairBasisCoordinator::new(
        cfg.clone(),
        SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap(),
        SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap(),
        1_000.0,
        day_d1,
        None,
    )
    .unwrap();
    coord2
        .attach_cash_guard_path(guard_path.clone(), day_d1)
        .unwrap();
    assert_eq!(coord2.intra_window_unpriced_reserve_usd(), 50.0);
    let fresh = VenueAccountState {
        observed_at_ms: t_restart,
        ..stale
    };
    coord2.maybe_clear_startup_unpriced_reserve(&fresh, &fresh, t_restart);
    assert_eq!(coord2.intra_window_unpriced_reserve_usd(), 0.0);
    assert_eq!(coord2.metrics().unpriced_loss_reserve_usd, 0.0);
    assert_eq!(coord2.last_unpriced_reserve_ms(), 0);
    assert_eq!(
        coord2.incomplete_cash_or_reserve_entry_block(t_restart, None),
        None
    );
    let disk_cleared = read_json(&guard_path);
    assert_eq!(disk_cleared["intra_window_unpriced_reserve_usd"], 0.0);
    assert_eq!(disk_cleared["unpriced_loss_reserve_usd"], 0.0);
    assert_eq!(disk_cleared["carried_over_reserve_only"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn failed_startup_never_mutates_prior_day_cash_guard_before_journal_and_venue_checks() {
    // [P2-1] Portfolio: Slot 0 has a Day D-1 cash_guard (eligible to roll over), while Slot 1
    // fails ExecutionJournal::open_and_check_restart (dirty journal). Slot 0's file MUST stay byte-exact!
    let dir_p = tmp_dir("p2-1-port");
    let cfg0 = rollover_cfg("p21_slot0", 3, 0.25);
    let mut cfg1 = rollover_cfg("p21_slot1", 3, 0.25);
    cfg1.primary.market = "xyz:AAPL".to_owned();
    cfg1.hedge.market = "io:AAPL".to_owned();

    let prev_day = utc_day_from_ms(SystemClock.now_unix_ms()) - 1;
    let guard0_path = dir_p.join("p21_slot0.cash_guard.json");
    let orig_bytes = format!(
        r#"{{"utc_day":{prev_day},"incomplete_cash_cycles":2,"unpriced_loss_reserve_usd":15.0,"intra_window_unpriced_reserve_usd":0.0,"last_unpriced_reserve_ms":1}}"#
    );
    std::fs::write(&guard0_path, &orig_bytes).unwrap();

    // Create a clean Slot 1 journal bound to a DIFFERENT account scope so history.check_venue fails.
    let p1 = SimVenuePort::new(cfg1.primary.clone(), 500.0).unwrap();
    let h1 = SimVenuePort::new(cfg1.hedge.clone(), 500.0).unwrap();
    let mut j1 =
        ExecutionJournal::open_and_check_restart(&dir_p.join("p21_slot1.journal.jsonl")).unwrap();
    j1.write_session_start(
        "wrong-venue-scope",
        OrderIdentityScope::PORTFOLIO_TRACK,
        &cfg1.pair_id,
        JournalNs(1),
    )
    .unwrap();
    j1.write_clean_shutdown(JournalNs(2)).unwrap();
    drop(j1);

    let opts_p = PairBasisRunOptions {
        state_dir: dir_p.clone(),
        confirm_live_canary: true,
        max_duration_secs: Some(0),
        ..Default::default()
    };
    assert!(
        run_guarded_portfolio_loop(
            "p21_port",
            200.0,
            vec![
                (
                    cfg0.clone(),
                    SimVenuePort::new(cfg0.primary.clone(), 500.0).unwrap(),
                    SimVenuePort::new(cfg0.hedge.clone(), 500.0).unwrap(),
                ),
                (cfg1, p1, h1),
            ],
            &opts_p,
            ShutdownLatch::new(),
            |_, _, _| None,
        )
        .await
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(&guard0_path).unwrap(),
        orig_bytes,
        "aborted portfolio startup must not roll or mutate Slot 0 cash_guard on disk"
    );
    let _ = std::fs::remove_dir_all(&dir_p);

    // [P2-1] Single-pair: history.check_venue mismatch must not mutate prior-day cash_guard.
    let dir_s = tmp_dir("p2-1-single");
    let cfg_s = rollover_cfg("p21_single", 3, 0.25);
    let guard_s = dir_s.join("p21_single.cash_guard.json");
    let orig_s = format!(
        r#"{{"utc_day":{},"incomplete_cash_cycles":2,"unpriced_loss_reserve_usd":15.0,"intra_window_unpriced_reserve_usd":0.0,"last_unpriced_reserve_ms":1}}"#,
        utc_day_from_ms(DAY_D1_POST_MIDNIGHT_MS) - 1
    );
    std::fs::write(&guard_s, &orig_s).unwrap();
    let mut js =
        ExecutionJournal::open_and_check_restart(&dir_s.join("p21_single.journal.jsonl")).unwrap();
    js.write_session_start(
        "wrong-single-scope",
        OrderIdentityScope::SINGLE_TRACK,
        &cfg_s.pair_id,
        JournalNs(1),
    )
    .unwrap();
    js.write_clean_shutdown(JournalNs(2)).unwrap();
    drop(js);

    let opts_s = PairBasisRunOptions {
        state_dir: dir_s.clone(),
        confirm_live_canary: true,
        max_duration_secs: Some(0),
        ..Default::default()
    };
    let clock = VirtualClock::new(DAY_D1_POST_MIDNIGHT_MS);
    assert!(
        run_guarded_pair_loop_with_clock(
            cfg_s.clone(),
            SimVenuePort::new(cfg_s.primary.clone(), 500.0).unwrap(),
            SimVenuePort::new(cfg_s.hedge.clone(), 500.0).unwrap(),
            &opts_s,
            ShutdownLatch::new(),
            &clock,
            |_| None,
        )
        .await
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(&guard_s).unwrap(),
        orig_s,
        "aborted single-pair startup must not mutate prior-day cash_guard on disk"
    );
    let _ = std::fs::remove_dir_all(&dir_s);
}
