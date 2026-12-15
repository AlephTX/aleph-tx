//! Guarded, fail-closed live/dry-run runtime loop for any exchange-agnostic [`PairBasisConfig`].
//!
//! Enforces exclusive process locking, durable `ExecutionJournal` restart safety, flat-start
//! pre-checks, optional live multi-exchange cross-stablecoin FX quorum, periodic authoritative
//! reconciliation, and mandatory fail-closed shutdown verification across ANY two [`VenuePort`]s.

#[cfg(test)]
#[path = "pair_basis_runner_tests.rs"]
mod tests;

use crate::daily_loss::utc_day_from_ms;
use crate::runtime::app_harness::{ProcessLockGuard, ShutdownLatch};
use crate::runtime::runners::arcus_xyz::pegs;
use crate::runtime::venue_port::adapters::{SharedShmFeedHandle, ShmBookPort};
use crate::runtime::venue_port::live::{
    connect_live_port, load_env_files, validate_live_ports_hl_safety,
};
use crate::runtime::venue_port::{PairCapabilityAudit, VenuePort};
use crate::shm_book::ShmPairFeedConfig;
use crate::strategy::basis_core::session_regime_at;
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairBasisMetrics,
};
use crate::telemetry_sink::{SessionInfo, StrategySnapshot, TelemetrySink};
use aleph_domain::{Clock, JournalNs, SystemClock};
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MAX_CONSECUTIVE_RECONCILE_FAILURES: u32 = 3;
const MAX_CONSECUTIVE_STEP_FAILURES: u32 = 10;
const PEG_MAX_FUTURE_SKEW_MS: u64 = 5_000;

/// Operator options for [`run_guarded_pair_loop`] and [`run_live_canary`].
#[derive(Debug, Clone)]
pub struct PairBasisRunOptions {
    pub env_files: Vec<String>,
    pub state_dir: PathBuf,
    pub confirm_live_canary: bool,
    pub poll_ms: u64,
    pub reconcile_interval_ms: u64,
    pub max_duration_secs: Option<u64>,
}

impl Default for PairBasisRunOptions {
    fn default() -> Self {
        Self {
            env_files: Vec::new(),
            state_dir: PathBuf::from(".agent-state/pair_basis"),
            confirm_live_canary: false,
            poll_ms: 100,
            reconcile_interval_ms: 30_000,
            max_duration_secs: None,
        }
    }
}

/// Deterministic summary emitted after the guarded runner exits and completes shutdown verification.
#[derive(Debug, Clone, Serialize)]
pub struct PairBasisSessionReport {
    pub pair_id: String,
    pub dry_run: bool,
    pub session_epoch: u16,
    pub audit: PairCapabilityAudit,
    pub initial_equity_usd: f64,
    pub final_primary_position: String,
    pub final_hedge_position: String,
    pub stop_reason: String,
    pub clean_shutdown_verified: bool,
    pub metrics: PairBasisMetrics,
}

fn now_unix_ms() -> u64 {
    SystemClock.now_unix_ms()
}

fn sanitize_pair_id(pair_id: &str) -> Result<String> {
    let trimmed = pair_id.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "pair_id '{pair_id}' must contain only ASCII alphanumeric, '_' or '-'"
    );
    Ok(trimmed.to_owned())
}

fn build_shm_ports(cfg: &PairBasisConfig) -> (Option<ShmBookPort>, Option<ShmBookPort>) {
    let (Some(bbo), Some(depth), Some(sym)) = (
        cfg.shm_bbo_path.as_deref(),
        cfg.shm_depth_path.as_deref(),
        cfg.primary.shm_symbol_id.or(cfg.hedge.shm_symbol_id),
    ) else {
        return (None, None);
    };
    let p_ex = cfg
        .primary
        .shm_exchange_id
        .unwrap_or_else(|| cfg.primary.venue.default_shm_exchange_id());
    let h_ex = cfg
        .hedge
        .shm_exchange_id
        .unwrap_or_else(|| cfg.hedge.venue.default_shm_exchange_id());
    let shm_cfg = ShmPairFeedConfig {
        enabled: true,
        bbo_shm_path: bbo.to_owned(),
        depth_shm_path: depth.to_owned(),
        symbol_id: sym,
        primary_exchange_id: p_ex,
        hedge_exchange_id: h_ex,
    };
    let Ok(Some(feed)) = SharedShmFeedHandle::open(&shm_cfg) else {
        return (None, None);
    };
    let p = ShmBookPort::from_shared_feed(cfg.primary.clone(), p_ex, feed.clone()).ok();
    let h = ShmBookPort::from_shared_feed(cfg.hedge.clone(), h_ex, feed).ok();
    (p, h)
}

/// Core exchange-agnostic guarded loop operable over any [`VenuePort`] pair (live or simulated).
pub async fn run_guarded_pair_loop<P, H, F>(
    cfg: PairBasisConfig,
    primary: P,
    hedge: H,
    opts: &PairBasisRunOptions,
    shutdown: ShutdownLatch,
    mut fx_provider: F,
) -> Result<PairBasisSessionReport>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(u64) -> Option<FxQuote>,
{
    let audit = cfg.validate()?;
    if !cfg.dry_run {
        ensure!(
            opts.confirm_live_canary,
            "refusing live execution without --confirm-live-canary (set dry_run=true or pass explicit confirmation)"
        );
    }
    ensure!(opts.poll_ms > 0, "poll_ms must be > 0");
    ensure!(
        opts.reconcile_interval_ms > 0,
        "reconcile_interval_ms must be > 0"
    );

    let safe_id = sanitize_pair_id(&cfg.pair_id)?;
    std::fs::create_dir_all(&opts.state_dir)
        .with_context(|| format!("creating state_dir {}", opts.state_dir.display()))?;
    let lock_path = opts.state_dir.join(format!("{safe_id}.lock"));
    let _lock = ProcessLockGuard::acquire(&lock_path)?;

    let journal_path = opts.state_dir.join(format!("{safe_id}.journal.jsonl"));
    let mut journal = ExecutionJournal::open_and_check_restart(&journal_path)?;

    // Authoritative flat-start preflight BEFORE recording SessionStart.
    let start_ms = now_unix_ms();
    let (p_acct, h_acct) = tokio::try_join!(
        primary.fetch_account(start_ms),
        hedge.fetch_account(start_ms),
    )
    .context("initial authoritative venue account preflight failed")?;
    ensure!(
        p_acct.is_authoritative && h_acct.is_authoritative,
        "initial account state must be authoritative on both venues"
    );
    let constraints = cfg.to_leg_constraints()?;
    let dust_qty = constraints
        .primary_step_size
        .min(constraints.hedge_step_size)
        * Decimal::new(5, 1);
    ensure!(
        p_acct.open_orders_count == 0 && h_acct.open_orders_count == 0,
        "refusing startup with open orders: primary={}, hedge={}",
        p_acct.open_orders_count,
        h_acct.open_orders_count
    );
    ensure!(
        p_acct.position_qty.abs() <= dust_qty && h_acct.position_qty.abs() <= dust_qty,
        "refusing non-flat startup: primary_pos={}, hedge_pos={}",
        p_acct.position_qty,
        h_acct.position_qty
    );
    let initial_equity_usd = p_acct.equity_usd + h_acct.equity_usd;
    ensure!(
        initial_equity_usd.is_finite() && initial_equity_usd > 0.0,
        "initial combined equity must be positive and finite, got {initial_equity_usd}"
    );

    let session_epoch = journal.session_epoch();
    journal.write_session_start(
        format!(
            "{}_{}",
            cfg.primary.venue.as_str(),
            cfg.hedge.venue.as_str()
        ),
        "track02_pair_basis",
        cfg.pair_id.clone(),
        JournalNs(start_ms.saturating_mul(1_000_000)),
    )?;

    let daily_loss_path = opts.state_dir.join(format!("{safe_id}.daily_loss.json"));
    let mut coord = PairBasisCoordinator::new_with_daily_loss_path(
        cfg.clone(),
        primary,
        hedge,
        initial_equity_usd,
        utc_day_from_ms(start_ms),
        Some(journal),
        Some(daily_loss_path),
    )?;

    let telemetry_sink = TelemetrySink::from_env(&SessionInfo {
        session_id: format!("pair-basis-{safe_id}-{start_ms}"),
        network: "mainnet".to_owned(),
        exchange: "pair_basis".to_owned(),
        symbol: safe_id.clone(),
        market_id: 0,
        account: 0,
        hedge_account: Some(cfg.hedge.venue.as_str().to_owned()),
    });
    let mut last_equity = initial_equity_usd;
    let mut last_avail = p_acct.available_margin_usd + h_acct.available_margin_usd;
    let emit_snap =
        |sink: &Option<TelemetrySink>, coord: &PairBasisCoordinator<P, H>, eq: f64, avail: f64| {
            let Some(sink) = sink else {
                return;
            };
            let margin_usage = if eq > 0.0 {
                ((eq - avail).max(0.0) / eq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let m = coord.metrics();
            sink.snapshot(StrategySnapshot {
                equity: eq,
                session_start_equity: initial_equity_usd,
                available_balance: avail,
                margin_usage,
                confirmed_position: (coord.core().inv_primary() + coord.core().inv_hedge())
                    .abs()
                    .to_f64()
                    .unwrap_or(0.0),
                pending_exposure: coord.open_notional_usd(),
                total_fees: m.total_est_fees_usd,
                fill_count: m.executed_entries + m.executed_exits,
                orders_placed: m.signals_enter + m.signals_exit,
                orders_rejected: m.orphan_unwinds,
                daily_loss: Some(coord.daily_loss_snapshot()),
                defense_regime: Some(if coord.is_halted() { "halt" } else { "normal" }),
                ..StrategySnapshot::default()
            });
        };
    emit_snap(&telemetry_sink, &coord, last_equity, last_avail);

    let started = Instant::now();
    let mut last_reconcile = started;
    let mut last_snapshot = started;
    let mut consecutive_reconcile_err: u32 = 0;
    let mut consecutive_step_err: u32 = 0;

    // Main loop NEVER early-returns via `?` so fail-closed shutdown ALWAYS executes.
    let stop_reason = loop {
        if shutdown.is_triggered() {
            break "shutdown_signal".to_owned();
        }
        if let Some(max_secs) = opts.max_duration_secs
            && started.elapsed() >= Duration::from_secs(max_secs)
        {
            break "max_duration_elapsed".to_owned();
        }
        let now_ms = now_unix_ms();
        let fx = if audit.requires_cross_stablecoin_peg {
            fx_provider(now_ms)
        } else {
            None
        };
        match coord.step(now_ms, fx, session_regime_at(now_ms)).await {
            Ok(_) => {
                consecutive_step_err = 0;
                if coord.is_halted() {
                    emit_snap(&telemetry_sink, &coord, last_equity, last_avail);
                    break "coordinator_halted".to_owned();
                }
            }
            Err(err) => {
                consecutive_step_err = consecutive_step_err.saturating_add(1);
                tracing::warn!(
                    pair_id = %cfg.pair_id,
                    consecutive_step_err,
                    error = %err,
                    "pair_basis tick failed"
                );
                if coord.is_halted() {
                    emit_snap(&telemetry_sink, &coord, last_equity, last_avail);
                    break format!("coordinator_halted:{err}");
                }
                if consecutive_step_err >= MAX_CONSECUTIVE_STEP_FAILURES {
                    break format!("step_error_limit:{err}");
                }
            }
        }

        if last_reconcile.elapsed() >= Duration::from_millis(opts.reconcile_interval_ms) {
            last_reconcile = Instant::now();
            match coord.reconcile_from_venues(now_unix_ms()).await {
                Ok((pa, ha)) => {
                    consecutive_reconcile_err = 0;
                    last_equity = pa.equity_usd + ha.equity_usd;
                    last_avail = pa.available_margin_usd + ha.available_margin_usd;
                }
                Err(err) => {
                    consecutive_reconcile_err = consecutive_reconcile_err.saturating_add(1);
                    tracing::warn!(
                        pair_id = %cfg.pair_id,
                        consecutive_reconcile_err,
                        error = %err,
                        "periodic account reconciliation failed"
                    );
                    if coord.is_halted()
                        || consecutive_reconcile_err >= MAX_CONSECUTIVE_RECONCILE_FAILURES
                    {
                        emit_snap(&telemetry_sink, &coord, last_equity, last_avail);
                        break format!("reconcile_halt:{err}");
                    }
                }
            }
        }

        if last_snapshot.elapsed() >= Duration::from_secs(5) {
            last_snapshot = Instant::now();
            emit_snap(&telemetry_sink, &coord, last_equity, last_avail);
        }

        tokio::time::sleep(Duration::from_millis(opts.poll_ms)).await;
    };

    // Gracefully flatten non-halted live legs, then enforce fail-closed shutdown verification.
    if let Err(err) = coord.flatten_for_shutdown(now_unix_ms()).await {
        tracing::warn!(
            pair_id = %cfg.pair_id,
            error = %err,
            "pair_basis shutdown flatten error; proceeding to fail-closed verification"
        );
    }
    let shutdown_res = coord.verify_clean_shutdown(now_unix_ms()).await;
    emit_snap(&telemetry_sink, &coord, last_equity, last_avail);
    if let Some(sink) = &telemetry_sink
        && let Err(err) = sink.stopped().await
    {
        tracing::warn!(pair_id = %cfg.pair_id, error = %err, "pair_basis telemetry stop marker failed");
    }
    let report = PairBasisSessionReport {
        pair_id: cfg.pair_id,
        dry_run: cfg.dry_run,
        session_epoch,
        audit,
        initial_equity_usd,
        final_primary_position: coord.core().inv_primary().to_string(),
        final_hedge_position: coord.core().inv_hedge().to_string(),
        stop_reason,
        clean_shutdown_verified: shutdown_res.is_ok(),
        metrics: coord.metrics().clone(),
    };
    if let Err(err) = shutdown_res {
        bail!(
            "pair_basis session {} shutdown unverified (restart blocked until reconciled): {err}",
            report.pair_id
        );
    }
    Ok(report)
}

/// Connect live exchange-backed [`VenuePort`]s, optional SHM + 3-exchange FX quorum, and run guarded canary.
pub async fn run_live_canary(
    cfg: PairBasisConfig,
    opts: PairBasisRunOptions,
) -> Result<PairBasisSessionReport> {
    let audit = cfg.validate()?;
    if !cfg.dry_run {
        ensure!(
            opts.confirm_live_canary,
            "refusing live execution without --confirm-live-canary"
        );
    }
    let env_map = load_env_files(&opts.env_files)?;
    let require_signer = !cfg.dry_run;
    let (p_shm, h_shm) = build_shm_ports(&cfg);
    let (p_port, h_port) = tokio::try_join!(
        connect_live_port(
            cfg.primary.clone(),
            &env_map,
            p_shm,
            cfg.max_book_age_ms,
            require_signer
        ),
        connect_live_port(
            cfg.hedge.clone(),
            &env_map,
            h_shm,
            cfg.max_book_age_ms,
            require_signer
        ),
    )?;
    validate_live_ports_hl_safety(&[(&cfg.primary, &p_port), (&cfg.hedge, &h_port)])?;

    let peg_rx = if audit.requires_cross_stablecoin_peg {
        let initial = pegs::probe_once(true, PEG_MAX_FUTURE_SKEW_MS, &SystemClock).await?;
        let rx = pegs::start_feed(true, PEG_MAX_FUTURE_SKEW_MS, SystemClock)?;
        Some((initial, rx))
    } else {
        None
    };

    let primary_ccy = audit.primary_settlement.clone();
    let hedge_ccy = audit.hedge_settlement.clone();
    let max_fx_age = cfg.cross_stablecoin_max_fx_age_ms;

    let shutdown = ShutdownLatch::new();
    let sig_handle = shutdown.install_signal_handlers()?;
    let res = run_guarded_pair_loop(cfg, p_port, h_port, &opts, shutdown, move |now_ms| {
        let (initial, rx) = peg_rx.as_ref()?;
        let snap = *rx.borrow();
        snap.fx_quote_for(
            &primary_ccy,
            &hedge_ccy,
            now_ms,
            max_fx_age,
            PEG_MAX_FUTURE_SKEW_MS,
        )
        .or_else(|| {
            initial.fx_quote_for(
                &primary_ccy,
                &hedge_ccy,
                now_ms,
                max_fx_age,
                PEG_MAX_FUTURE_SKEW_MS,
            )
        })
    })
    .await;
    sig_handle.abort();
    res
}
