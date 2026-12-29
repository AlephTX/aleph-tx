//! Shadow observer, live guarded canary loop, clean shutdown verification, and `--flatten-once`
//! for `lighter_queue_mm`.

#[path = "live_ops.rs"]
mod ops;
#[path = "live_public_trades.rs"]
mod public_trades;
#[path = "live_reconcile.rs"]
mod reconcile;
#[path = "telemetry_writer.rs"]
mod telemetry_writer;
#[cfg(test)]
pub(super) use ops::flatten_once_with_api;
pub use ops::run_flatten_once;
use ops::{dispatch_command, perform_clean_shutdown};
use reconcile::{apply_drained_fills, reconcile_inflight_orders};
use telemetry_writer::{SessionTelemetryGuard, append_telemetry_line};

use super::config::LighterQueueMmConfig;
use super::oms::{LighterQueueOms, OmsCommand, SideSlot, TargetBookPoll};
use super::preflight::{
    load_config, meta_pre_close, parse_lighter_creds_from_env_map, session_blocks_entries,
    verify_margin_fit,
};
use super::venue::{
    CancelOutcome, LiveLighterQueueApi, OrderLookupStatus, PlaceOutcome, PrivateDrainSnapshot,
    QueueVenueApi,
};
use super::{read_env_map, resolve_lighter_domain};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::execution::{ExecutionJournal, ExecutionJournalRecord, JournalNs};
use crate::order_budget::{
    DEFAULT_SHARED_QUOTA_CAPACITY, LighterStandardBudget, LighterTxType, OrderIntentClass,
    SharedQuotaBacking,
};
use crate::runtime::app_harness::{
    ProcessLockGuard, ShutdownLatch, await_shutdown_signal, lock_current_memory,
    pin_current_thread_core,
};
use crate::runtime::own_order_book::{BookLevel, MAX_BOOK_LEVELS, strip_own_resting_orders};
use crate::runtime::panic_guard::{LiveLoopPanic, LivePanicHookGuard, catch_unwind_result};
use crate::runtime::runners::shadow::{ShmSlotDecode, decode_shm_message};
use crate::shm_reader::{NUM_SYMBOLS, ShmReader};
use crate::strategy::queue_priority_mm::{QuoteSide, VenueBookUpdate, quantize_down};
use aleph_abi::DEPTH_LEVELS;
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

const INFLIGHT_STALE_RECONCILE_MS: u64 = 4_000;
const CANCEL_RETRY_BACKOFF_MS: u64 = 250;

fn journal_ns_from_ms(ms: u64) -> Result<JournalNs> {
    let ns = ms.saturating_mul(1_000_000);
    ensure!(ns > 0, "journal timestamp must be positive");
    Ok(JournalNs(ns))
}

/// A failed write must stop new entries without short-circuiting shutdown cleanup.
struct SessionJournal<'a> {
    wal: &'a mut ExecutionJournal,
    write_failed: bool,
    // Submission time of each intent still waiting for a terminal venue receipt.
    tracked: HashMap<i64, u64>,
}

impl SessionJournal<'_> {
    fn persist(&mut self, record: &ExecutionJournalRecord) -> Result<()> {
        self.wal.append(record).inspect_err(|_| {
            self.write_failed = true;
        })
    }

    fn outcome(&mut self, record: &ExecutionJournalRecord) {
        if let Err(err) = self.persist(record) {
            tracing::error!(error = %err, "failed to persist order outcome");
        }
    }

    fn check(&self) -> Result<()> {
        ensure!(!self.write_failed, "execution journal write failed");
        Ok(())
    }
}

fn build_budget(cfg: &LighterQueueMmConfig) -> Result<LighterStandardBudget> {
    let mut budget =
        LighterStandardBudget::new(45, 60_000, 3)?.with_tx_type_soft_cap(cfg.max_tx_per_min)?;
    if let Some(ref dir) = cfg.shared_quota_dir {
        let rest =
            SharedQuotaBacking::open(dir.join("lighter_rest.qta"), DEFAULT_SHARED_QUOTA_CAPACITY)?;
        let create = SharedQuotaBacking::open(
            dir.join("lighter_create.qta"),
            DEFAULT_SHARED_QUOTA_CAPACITY,
        )?;
        let cancel = SharedQuotaBacking::open(
            dir.join("lighter_cancel.qta"),
            DEFAULT_SHARED_QUOTA_CAPACITY,
        )?;
        budget = budget
            .with_shared_backing(rest)
            .with_shared_tx_backing(LighterTxType::CreateOrder, create)
            .with_shared_tx_backing(LighterTxType::CancelOrder, cancel);
    }
    Ok(budget)
}

pub(super) fn strip_target_book_for_oms(
    mut book: VenueBookUpdate,
    oms: &LighterQueueOms,
) -> TargetBookPoll {
    let (own_quotes, own_len) = oms.own_strippable_quotes();
    if own_len == 0 {
        return TargetBookPoll::Valid(book);
    }
    let tick = Decimal::new(1, u32::from(oms.arm().price_decimals));
    let mut raw_bids = [BookLevel::default(); MAX_BOOK_LEVELS];
    let mut b_len = 0_usize;
    for &(px, sz) in book.bids.iter().take(MAX_BOOK_LEVELS) {
        let Some(lvl) = BookLevel::from_f64_quantized(px, sz, tick) else {
            return TargetBookPoll::InvalidOrCrossed;
        };
        raw_bids[b_len] = lvl;
        b_len += 1;
    }
    let mut raw_asks = [BookLevel::default(); MAX_BOOK_LEVELS];
    let mut a_len = 0_usize;
    for &(px, sz) in book.asks.iter().take(MAX_BOOK_LEVELS) {
        let Some(lvl) = BookLevel::from_f64_quantized(px, sz, tick) else {
            return TargetBookPoll::InvalidOrCrossed;
        };
        raw_asks[a_len] = lvl;
        a_len += 1;
    }
    let stripped = strip_own_resting_orders(
        &raw_bids[..b_len],
        &raw_asks[..a_len],
        &own_quotes[..own_len],
    );
    if !stripped.is_valid() {
        return TargetBookPoll::InvalidOrCrossed;
    }
    book.bids = stripped
        .bids()
        .iter()
        .filter_map(|l| Some((l.price.to_f64()?, l.qty.to_f64()?)))
        .collect();
    book.asks = stripped
        .asks()
        .iter()
        .filter_map(|l| Some((l.price.to_f64()?, l.qty.to_f64()?)))
        .collect();
    TargetBookPoll::Valid(book)
}

pub(super) fn read_shm_tick_into_oms(
    reader: &mut ShmReader,
    depth_reader: Option<&aleph_shm::ShmDepthReader>,
    cfg: &LighterQueueMmConfig,
    oms: &mut LighterQueueOms,
    last_depth_recv_ms: &mut u64,
    now_ms: u64,
) -> (TargetBookPoll, Vec<OmsCommand>) {
    let sid = cfg.arm.symbol_id;
    let mut shield_cmds = Vec::new();
    for &ref_exch in &cfg.arm.ref_exchange_ids {
        if let ShmSlotDecode::Valid(r) =
            decode_shm_message(reader.read_slot(sid, ref_exch), ref_exch, sid)
        {
            let ref_rx_ms = r.feeder_receipt_ms.unwrap_or(r.recv_ms);
            let cmds = oms.on_reference_bbo(
                ref_exch, r.bid, r.bid_sz, r.ask, r.ask_sz, ref_rx_ms, now_ms,
            );
            shield_cmds.extend(cmds);
        }
    }
    let target = match decode_shm_message(
        reader.read_slot(sid, cfg.arm.target_exchange_id),
        cfg.arm.target_exchange_id,
        sid,
    ) {
        ShmSlotDecode::Valid(t) => {
            let tgt_rx_ms = t.feeder_receipt_ms.unwrap_or(t.recv_ms);
            if let Some(dr) = depth_reader
                && let Some(l2) = super::super::shadow::depth::decode_aligned_l2_snapshot(
                    dr,
                    sid,
                    cfg.arm.target_exchange_id,
                    &t,
                    super::super::shadow::depth::DEFAULT_MAX_L2_L1_SKEW_MS,
                    last_depth_recv_ms,
                )
            {
                let bids = l2
                    .bids
                    .as_slice()
                    .iter()
                    .take(DEPTH_LEVELS)
                    .map(|l| (l.price, l.size))
                    .collect();
                let asks = l2
                    .asks
                    .as_slice()
                    .iter()
                    .take(DEPTH_LEVELS)
                    .map(|l| (l.price, l.size))
                    .collect();
                strip_target_book_for_oms(
                    VenueBookUpdate {
                        bids,
                        asks,
                        received_at_ms: l2.feeder_receipt_ms.unwrap_or(tgt_rx_ms),
                        source_ms: Some(t.recv_ms),
                    },
                    oms,
                )
            } else {
                strip_target_book_for_oms(
                    VenueBookUpdate {
                        bids: vec![(t.bid, t.bid_sz)],
                        asks: vec![(t.ask, t.ask_sz)],
                        received_at_ms: tgt_rx_ms,
                        source_ms: Some(t.recv_ms),
                    },
                    oms,
                )
            }
        }
        ShmSlotDecode::InvalidOrCrossed => TargetBookPoll::InvalidOrCrossed,
        ShmSlotDecode::Empty => TargetBookPoll::Empty,
    };
    (target, shield_cmds)
}

/// Zero-credential read-only SHM shadow observer driving the exact `LighterQueueOms`.
pub fn run_shadow(config_path: &Path, duration_secs: u64) -> Result<serde_json::Value> {
    let cfg = load_config(config_path)?;
    let shm_str = cfg.shm_path.to_str().context("non-UTF8 shm_path")?;
    let mut reader = ShmReader::open(shm_str, NUM_SYMBOLS)?;
    let depth_reader = if cfg.use_shm_depth {
        super::super::shadow::depth::open_optional_depth_reader(shm_str, NUM_SYMBOLS)
    } else {
        None
    };
    let clock = SystemClock;
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        cfg.defense,
    )?;
    let start_ms = clock.now_unix_ms();
    let end_ms = start_ms.saturating_add(duration_secs.saturating_mul(1_000));
    let mut public_trades = public_trades::LighterQueuePublicTradeFeed::open(&cfg)?;
    let mut last_depth_recv_ms = 0_u64;
    let mut shadow_places = 0_u64;
    let mut shadow_cancels = 0_u64;

    while clock.now_unix_ms() < end_ms && !oms.is_halted() {
        let now_ms = clock.now_unix_ms();
        let (target, mut shield_cmds) = read_shm_tick_into_oms(
            &mut reader,
            depth_reader.as_ref(),
            &cfg,
            &mut oms,
            &mut last_depth_recv_ms,
            now_ms,
        );
        let fresh_book = match &target {
            TargetBookPoll::Valid(b) => Some(b),
            _ => None,
        };
        shield_cmds.extend(public_trades.drain_into_oms(&mut oms, fresh_book, now_ms));
        shadow_cancels += shield_cmds.len() as u64;
        let cmds = oms.evaluate_tick(
            target,
            now_ms,
            session_blocks_entries(&cfg, now_ms) || public_trades.blocks_new_entries(),
            0.0,
            false,
            false,
        );
        for c in cmds {
            match c {
                OmsCommand::PlaceAlo { .. } => shadow_places += 1,
                OmsCommand::CancelOrder { .. } => shadow_cancels += 1,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(cfg.poll_interval_ms));
    }

    Ok(json!({
        "status": "shadow_complete",
        "symbol": cfg.arm.symbol,
        "market_id": cfg.arm.market_id,
        "duration_secs": duration_secs,
        "ticks": oms.counters.ticks,
        "shadow_place_signals": shadow_places,
        "shadow_cancel_signals": shadow_cancels,
        "shield_cancels": oms.counters.shield_cancels,
        "defense_state": oms.defense_state().as_str(),
        "halted_reason": oms.halted_reason(),
        "last_target_bbo": oms.last_target_bbo(),
        "engine_telemetry": oms.engine().telemetry(),
    }))
}

/// Abstract market-data feed source for deterministic offline testing of the live loop.
pub trait TickSource {
    fn poll_tick(
        &mut self,
        cfg: &LighterQueueMmConfig,
        oms: &mut LighterQueueOms,
        now_ms: u64,
    ) -> (TargetBookPoll, Vec<OmsCommand>);

    fn entry_blocked_by_feed(&self) -> bool {
        false
    }
}

struct ShmTickSource {
    reader: ShmReader,
    depth_reader: Option<aleph_shm::ShmDepthReader>,
    public_trades: public_trades::LighterQueuePublicTradeFeed,
    last_depth_recv_ms: u64,
}

impl TickSource for ShmTickSource {
    fn poll_tick(
        &mut self,
        cfg: &LighterQueueMmConfig,
        oms: &mut LighterQueueOms,
        now_ms: u64,
    ) -> (TargetBookPoll, Vec<OmsCommand>) {
        let (target, mut shield_cmds) = read_shm_tick_into_oms(
            &mut self.reader,
            self.depth_reader.as_ref(),
            cfg,
            oms,
            &mut self.last_depth_recv_ms,
            now_ms,
        );
        let fresh_book = match &target {
            TargetBookPoll::Valid(b) => Some(b),
            _ => None,
        };
        shield_cmds.extend(self.public_trades.drain_into_oms(oms, fresh_book, now_ms));
        (target, shield_cmds)
    }

    fn entry_blocked_by_feed(&self) -> bool {
        self.public_trades.blocks_new_entries()
    }
}

/// Deterministic testable live-loop core driven by injected `QueueVenueApi`, `TickSource`, and `Clock`.
#[allow(clippy::too_many_arguments)]
pub async fn run_canary_live_with_api<C: Clock + 'static>(
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    ticks: &mut dyn TickSource,
    journal: &mut ExecutionJournal,
    latch: ShutdownLatch,
    duration_secs: Option<u64>,
    clock: &C,
    sleep_step: bool,
) -> Result<serde_json::Value> {
    ensure!(
        cfg.use_lighter_ws,
        "refusing live execution with use_lighter_ws = false"
    );
    let ws_ready = api.wait_ws_ready(Duration::from_secs(10)).await?;
    ensure!(
        ws_ready,
        "Lighter private WS did not reach ready snapshot within 10s; refusing live startup"
    );
    let _telemetry_guard = SessionTelemetryGuard::open(cfg.telemetry_path.as_deref());

    let startup_ms = clock.now_unix_ms();
    ensure!(
        !meta_pre_close(cfg, startup_ms),
        "META multi-day pre-close window"
    );
    let imf_bps = api.verify_startup_contract(cfg, startup_ms).await?;
    let open_orders = api.active_orders_count(startup_ms).await?;
    ensure!(
        open_orders == 0,
        "refusing live startup with {open_orders} open order(s) on market {}",
        cfg.arm.market_id
    );
    let start_acct = api.position_and_equity(true, startup_ms).await?;
    crate::runtime::runners::common_preflight::ensure_lighter_standard_account(
        start_acct.account_type,
    )?;
    super::preflight::verify_account_time(cfg, start_acct.transaction_time, clock.now_unix_ms())?;
    ensure!(
        start_acct.position_qty.abs() <= cfg.arm.dust_tolerance(),
        "refusing live startup with non-flat position ({}) on market {}",
        start_acct.position_qty,
        cfg.arm.market_id
    );
    let start_equity = start_acct
        .equity_usd
        .filter(|e| e.is_finite() && *e > 0.0)
        .context("missing positive starting equity")?;
    let start_avail = start_acct.available_balance_usd.unwrap_or(start_equity);
    let _ = verify_margin_fit(cfg, start_avail, imf_bps)?;

    let (start_bid, start_ask) = api
        .latest_bbo_rest(startup_ms)
        .await
        .context("startup BBO unavailable; refusing to start without exchange exposure cap")?;
    let start_mid = 0.5 * (start_bid + start_ask);
    ensure!(
        start_mid.is_finite() && start_mid > 0.0,
        "invalid startup mid ({start_mid})"
    );
    let max_base = (cfg.arm.strategy.max_position_notional_usd / start_mid) * 1.05;
    api.set_max_worst_case_position(max_base);
    api.set_reference_price_band(Some(start_mid), cfg.max_price_band_bps);

    let today = utc_day_from_ms(startup_ms);
    let mut daily_loss = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        start_equity,
        today,
    )?;
    daily_loss.check(start_equity, today)?;

    let mut budget = build_budget(cfg)?;
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        cfg.defense,
    )?;
    oms.set_session_start_ms(startup_ms);
    let baseline = api.drain_private(startup_ms).await;
    oms.seed_historical_trade_ids(baseline.new_fills.iter().map(|f| f.trade_id));
    let session_epoch = journal.session_epoch();
    journal.append(&ExecutionJournalRecord::SessionStart {
        session_epoch,
        venue: cfg.lighter_domain.clone(),
        track: "track03_lighter_queue_mm".to_owned(),
        symbol: cfg.arm.symbol.clone(),
        journal_ns: journal_ns_from_ms(startup_ms)?,
        context: None,
    })?;

    let journal = &mut SessionJournal {
        wal: journal,
        write_failed: false,
        tracked: HashMap::new(),
    };
    let deadline_ms = duration_secs.map(|s| startup_ms.saturating_add(s.saturating_mul(1_000)));
    let mut last_reconcile_ms = startup_ms;
    let mut last_observed_equity = start_equity;
    let mut reconcile_failures = 0u64;
    let mut consecutive_reconcile_failures = 0u64;
    let mut last_verified_ms = startup_ms;
    // The equity calendar has minute resolution. Keep it off the per-tick hot path.
    let mut checked_minute = startup_ms / 60_000;
    let mut in_pre_close = |ms: u64| {
        let minute = ms / 60_000;
        if minute == checked_minute {
            return false;
        }
        checked_minute = minute;
        meta_pre_close(cfg, ms)
    };
    let mut exit_reason = "shutdown_signal";
    let mut pending_receipt = None;

    let loop_result: Result<()> = async {
        'session: while !latch.is_triggered() {
            let now_ms = clock.now_unix_ms();
            if in_pre_close(now_ms) {
                exit_reason = "rwa_pre_close";
                break;
            }
            if deadline_ms.is_some_and(|dl| now_ms >= dl) {
                exit_reason = "duration_elapsed";
                break;
            }

            // 1. Drain private WS fills, active orders, and positions.
            let priv_snap = api.drain_private(now_ms).await;
            apply_drained_fills(&priv_snap, cfg, &mut oms, journal, now_ms)?;
            journal.check()?;
            for active in &priv_snap.active_orders {
                oms.on_order_resting(active.coi, Some(active.order_index));
            }
            if let Some(vpos) = priv_snap.position {
                oms.reconcile_venue_position(vpos, now_ms);
            }

            // Reconcile any tracked maker slot or inflight IOC whose WS state needs venue lookup.
            pending_receipt =
                reconcile_inflight_orders(cfg, api, &mut oms, journal, &priv_snap, now_ms).await?;
            if pending_receipt.is_some() {
                exit_reason = "ioc_receipt_pending_fill";
                break;
            }

            journal.check()?;

            // 2. Periodic REST equity & position reconciliation + DailyLossGuard check.
            let est_equity = start_equity + oms.total_pnl_usd();
            let cur_day = utc_day_from_ms(now_ms);
            if daily_loss.check(est_equity, cur_day).is_err() {
                exit_reason = "daily_loss_breach";
                break;
            }
            if now_ms.saturating_sub(last_reconcile_ms) >= cfg.rest_reconcile_interval_ms
                && !api.is_waf_tripped()
            {
                last_reconcile_ms = now_ms;
                let snap = api.position_and_equity(true, now_ms).await;
                if let Ok(snap) = snap
                    && snap.position_qty.is_finite()
                    && let Some(eq) = snap.equity_usd.filter(|v| v.is_finite())
                {
                    oms.reconcile_venue_position(snap.position_qty, now_ms);
                    last_observed_equity = eq;
                    if daily_loss.check(eq, cur_day).is_err() {
                        exit_reason = "daily_loss_rest_breach";
                        break;
                    }
                    last_verified_ms = now_ms;
                    consecutive_reconcile_failures = 0;
                } else {
                    reconcile_failures += 1;
                    consecutive_reconcile_failures += 1;
                    tracing::warn!(
                        consecutive_reconcile_failures,
                        age_ms = now_ms.saturating_sub(last_verified_ms),
                        "REST reconciliation incomplete; blocking entries until verified"
                    );
                }
            }

            // 3. Mature 1s / 5s markouts to telemetry.
            let tick_now_ms = clock.now_unix_ms();
            for mo in oms.mature_markouts(tick_now_ms) {
                append_telemetry_line(
                    cfg.telemetry_path.as_deref(),
                    &json!({"event": "markout", "data": mo}),
                );
            }

            // 4. Re-sample fresh clock after REST awaits, then read SHM market data.
            let (target, shield_cmds) = ticks.poll_tick(cfg, &mut oms, tick_now_ms);
            if let TargetBookPoll::Valid(ref b) = target
                && let Some(mid) = b.mid()
            {
                api.set_reference_price_band(Some(mid), cfg.max_price_band_bps);
            }
            for cmd in shield_cmds {
                dispatch_command(cmd, cfg, api, &mut oms, &mut budget, journal, clock).await?;
                journal.check()?;
            }

            // 5. Evaluate deterministic QueuePriorityMmEngine tick.
            let eval_now_ms = clock.now_unix_ms().max(tick_now_ms);
            if latch.is_triggered() {
                break;
            }
            if in_pre_close(eval_now_ms) {
                exit_reason = "rwa_pre_close";
                break;
            }
            let dl_util = daily_loss.drawdown_budget_ratio(est_equity.min(last_observed_equity));
            let budget_cd = budget.cooldown_remaining_ms(eval_now_ms) > 0;
            let budget_halt = budget.is_halted();
            let cmds = oms.evaluate_tick(
                target,
                eval_now_ms,
                priv_snap.entry_blocked
                    || consecutive_reconcile_failures != 0
                    || api.is_waf_tripped()
                    || ticks.entry_blocked_by_feed()
                    || session_blocks_entries(cfg, eval_now_ms),
                dl_util,
                budget_cd,
                budget_halt,
            );
            let mut halted_now = false;
            for cmd in cmds {
                if latch.is_triggered() {
                    break 'session;
                }
                if in_pre_close(clock.now_unix_ms()) {
                    exit_reason = "rwa_pre_close";
                    break 'session;
                }
                if let OmsCommand::Halt { reason } = cmd {
                    exit_reason = reason;
                    halted_now = true;
                    continue;
                }
                dispatch_command(cmd, cfg, api, &mut oms, &mut budget, journal, clock).await?;
                journal.check()?;
            }
            if halted_now || oms.is_halted() {
                if exit_reason == "shutdown_signal" {
                    exit_reason = oms.halted_reason().unwrap_or("engine_halt");
                }
                break;
            }
            if sleep_step {
                tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
            } else {
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }
    .await;
    if loop_result.is_err() {
        exit_reason = "loop_error";
    }

    // 6. Mandatory fail-closed clean shutdown (cancel all, reconcile, flatten residual, verify flat).
    let private_fill_gap = pending_receipt.is_some();
    let shutdown_res = perform_clean_shutdown(
        cfg,
        api,
        &mut oms,
        journal,
        clock,
        sleep_step,
        pending_receipt,
    )
    .await;

    let shutdown_res = shutdown_res.map_err(|err| {
        let stamp = journal_ns_from_ms(clock.now_unix_ms());
        match stamp.and_then(|ns| {
            journal
                .wal
                .write_shutdown_unverified(format!("{err:#}"), ns)
        }) {
            Ok(()) => err,
            Err(write_err) => err.context(format!(
                "could not record unverified shutdown: {write_err:#}"
            )),
        }
    });
    let clean_verified = shutdown_res.is_ok();
    let shutdown_err_msg = shutdown_res.as_ref().err().map(|e| format!("{e:#}"));
    let summary = json!({
        "status": if clean_verified { "clean_shutdown" } else { "shutdown_unverified" },
        "exit_reason": exit_reason,
        "shutdown_error": shutdown_err_msg,
        "symbol": cfg.arm.symbol,
        "market_id": cfg.arm.market_id,
        "start_equity_usd": start_equity,
        "last_observed_equity_usd": last_observed_equity,
        "reconcile_failures": reconcile_failures,
        "consecutive_reconcile_failures": consecutive_reconcile_failures,
        "realized_pnl_usd": (!private_fill_gap).then(|| oms.realized_pnl_usd()),
        "final_pos_qty": shutdown_res.as_ref().copied().unwrap_or_else(|_| oms.position_qty()),
        "counters": oms.counters,
        "defense_state": oms.defense_state().as_str(),
    });
    append_telemetry_line(
        cfg.telemetry_path.as_deref(),
        &json!({"event": "session_summary", "data": &summary}),
    );
    if let Err(err) = loop_result {
        return Err(match shutdown_res {
            Ok(_) => err,
            Err(shutdown) => err.context(format!("shutdown also failed: {shutdown:#}")),
        });
    }
    shutdown_res?;
    Ok(summary)
}

/// Production entry point for `--canary`.
pub async fn run_canary_live(
    config_path: &Path,
    env_path: &Path,
    confirm_live_canary: bool,
    duration_secs: Option<u64>,
) -> Result<serde_json::Value> {
    let cfg = load_config(config_path)?;
    cfg.require_live_authorized(confirm_live_canary)?;
    let env = read_env_map(env_path)?;
    let creds = parse_lighter_creds_from_env_map(&cfg, &env)?;
    let domain = resolve_lighter_domain(&cfg.network, &cfg.lighter_domain)?;

    // Exclusive per-(domain, account, market) host lock.
    let lock_path = Path::new("pids").join(format!(
        "lighter_queue_mm-{}-{}-m{}.lock",
        domain.lock_slug(),
        creds.account_index(),
        cfg.arm.market_id
    ));
    let _lock = ProcessLockGuard::acquire(&lock_path)?;
    let _host_locks = crate::runtime::account_locks::lock_lighter_market_live(
        domain.lock_slug(),
        creds.account_index(),
        &creds.all_api_key_indices(),
        i32::try_from(cfg.arm.market_id).context("lighter market_id out of i32 range")?,
    )?;

    if let Err(err) = pin_current_thread_core(
        std::env::var("ALEPH_PIN_CORE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok()),
    ) {
        tracing::warn!(error = %err, "core affinity pinning skipped");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall skipped");
    }

    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path)?;
    let shm_str = cfg.shm_path.to_str().context("non-UTF8 shm_path")?;
    let reader = ShmReader::open(shm_str, NUM_SYMBOLS)?;
    let depth_reader = if cfg.use_shm_depth {
        super::super::shadow::depth::open_optional_depth_reader(shm_str, NUM_SYMBOLS)
    } else {
        None
    };
    let public_trades = public_trades::LighterQueuePublicTradeFeed::open(&cfg)?;
    let mut tick_source = ShmTickSource {
        reader,
        depth_reader,
        public_trades,
        last_depth_recv_ms: 0,
    };

    let api = LiveLighterQueueApi::connect(&cfg, creds).await?;
    let clock = SystemClock;

    let latch = ShutdownLatch::new();
    let _panic_guard = LivePanicHookGuard::install("lighter_queue_mm", latch.clone());
    let sig_latch = latch.clone();
    tokio::spawn(async move {
        if let Ok(sig) = await_shutdown_signal() {
            sig.await;
        }
        sig_latch.trigger();
    });

    let run_res = catch_unwind_result(
        "lighter_queue_mm",
        &latch,
        run_canary_live_with_api(
            &cfg,
            &api,
            &mut tick_source,
            &mut journal,
            latch.clone(),
            duration_secs,
            &clock,
            true,
        ),
    )
    .await;

    if run_res
        .as_ref()
        .err()
        .is_some_and(|e| e.downcast_ref::<LiveLoopPanic>().is_some())
    {
        let _ = api.cancel_all(clock.now_unix_ms()).await;
    }
    run_res
}
