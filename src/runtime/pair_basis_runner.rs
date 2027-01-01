//! Guarded, fail-closed live/dry-run runtime loop for any exchange-agnostic [`PairBasisConfig`].
//!
//! Enforces exclusive process locking, durable `ExecutionJournal` restart safety, flat-start
//! pre-checks, optional live multi-exchange cross-stablecoin FX quorum, periodic authoritative
//! reconciliation, and mandatory fail-closed shutdown verification across ANY two [`VenuePort`]s.

#[cfg(test)]
#[path = "pair_basis_runner_shutdown_tests.rs"]
mod shutdown_tests;
#[cfg(test)]
#[path = "pair_basis_runner_tests.rs"]
mod tests;

use crate::daily_loss::utc_day_from_ms;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::pair_basis_portfolio::{
    connect_live_pair, lock_journals, read_history, sanitize_id, verify_single_after_shutdown,
};
use crate::runtime::runners::arcus_xyz::pegs;
use crate::runtime::venue_port::live::{load_env_files, validate_live_ports_hl_safety};
use crate::runtime::venue_port::{PairCapabilityAudit, VenuePort};
use crate::strategy::pair_basis::{
    FxQuote, OrderIdentityScope, PairBasisConfig, PairBasisCoordinator, PairBasisMetrics,
    PairStepOutcome,
};
use crate::telemetry_sink::{SessionInfo, StrategySnapshot, TelemetrySink};
use aleph_domain::{Clock, JournalNs, SystemClock};
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

const MAX_CONSECUTIVE_RECONCILE_FAILURES: u32 = 3;
const MAX_CONSECUTIVE_TRANSIENT_RECONCILE_FAILURES: u32 = 14;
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

/// Core exchange-agnostic guarded loop operable over any [`VenuePort`] pair (live or simulated).
pub async fn run_guarded_pair_loop<P, H, F>(
    cfg: PairBasisConfig,
    primary: P,
    hedge: H,
    opts: &PairBasisRunOptions,
    shutdown: ShutdownLatch,
    fx_provider: F,
) -> Result<PairBasisSessionReport>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(u64) -> Option<FxQuote> + Send,
{
    run_guarded_pair_loop_with_clock(
        cfg,
        primary,
        hedge,
        opts,
        shutdown,
        &SystemClock,
        fx_provider,
    )
    .await
}

pub(crate) async fn run_guarded_pair_loop_with_clock<P, H, C, F>(
    cfg: PairBasisConfig,
    primary: P,
    hedge: H,
    opts: &PairBasisRunOptions,
    shutdown: ShutdownLatch,
    clock: &C,
    mut fx_provider: F,
) -> Result<PairBasisSessionReport>
where
    P: VenuePort,
    H: VenuePort,
    C: Clock + Sync,
    F: FnMut(u64) -> Option<FxQuote> + Send,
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

    let safe_id = sanitize_id(&cfg.pair_id)?;
    std::fs::create_dir_all(&opts.state_dir)
        .with_context(|| format!("creating state_dir {}", opts.state_dir.display()))?;
    let _locks = lock_journals(&opts.state_dir, &safe_id, std::iter::empty())?;
    let scope = OrderIdentityScope::single();
    let history = read_history(&opts.state_dir, scope, std::iter::once(&cfg), false)?;
    history.check_venue(
        &cfg,
        &scope.namespace(&cfg).session_venue([&primary, &hedge]),
    )?;
    let cash_guard_path = opts.state_dir.join(format!("{safe_id}.cash_guard.json"));
    PairBasisCoordinator::<P, H>::check_cash_guard_startup(
        &cash_guard_path,
        utc_day_from_ms(clock.now_unix_ms()),
    )?;
    let journal_path = opts.state_dir.join(format!("{safe_id}.journal.jsonl"));
    let journal = ExecutionJournal::open_and_check_restart(&journal_path)?;

    // Authoritative flat-start preflight BEFORE recording SessionStart.
    let start_ms = clock.now_unix_ms();
    let (p_acct, h_acct) = tokio::try_join!(
        primary.fetch_account(start_ms),
        hedge.fetch_account(start_ms),
    )
    .context("initial authoritative venue account preflight failed")?;
    ensure!(
        p_acct.is_authoritative && h_acct.is_authoritative,
        "initial account state must be authoritative on both venues"
    );
    ensure!(
        p_acct.open_orders_count == 0 && h_acct.open_orders_count == 0,
        "refusing startup with open orders: primary={}, hedge={}",
        p_acct.open_orders_count,
        h_acct.open_orders_count
    );
    ensure!(
        p_acct.position_qty.is_zero() && h_acct.position_qty.is_zero(),
        "refusing non-flat startup: primary_pos={}, hedge_pos={}",
        p_acct.position_qty,
        h_acct.position_qty
    );
    let initial_equity_usd = p_acct.equity_usd + h_acct.equity_usd;
    ensure!(
        initial_equity_usd.is_finite() && initial_equity_usd > 0.0,
        "initial combined equity must be positive and finite, got {initial_equity_usd}"
    );

    // Constructing the guard can persist a daily loss breach and reject startup.
    // No session may be left open for a pair that was never eligible to dispatch.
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
    let venue = coord.session_venue();
    history.check_venue(&cfg, &venue)?;
    coord.attach_cash_guard_path(cash_guard_path, utc_day_from_ms(start_ms))?;
    coord.maybe_clear_startup_unpriced_reserve(&p_acct, &h_acct, start_ms);
    let (_, journal) = coord.undispatched_journal()?;
    let session_epoch = journal.session_epoch();
    journal.write_session_start(
        venue,
        OrderIdentityScope::SINGLE_TRACK,
        cfg.pair_id.clone(),
        JournalNs(start_ms.saturating_mul(1_000_000)),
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
    let interval = Duration::from_millis(opts.reconcile_interval_ms);
    let mut due = started + interval;
    let mut poll_at = started;
    let mut reconcile_retry_after: Option<Instant> = None;
    let mut reconcile_limited = [false; 2];
    let mut last_snapshot = started;
    let mut consecutive_reconcile_err: u32 = 0;
    let mut consecutive_hard_reconcile_err: u32 = 0;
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
        let blocked = |_| {
            if shutdown.is_triggered() {
                Some("shutdown_signal")
            } else if opts
                .max_duration_secs
                .is_some_and(|s| started.elapsed() >= Duration::from_secs(s))
            {
                Some("max_duration_elapsed")
            } else {
                None
            }
        };
        let was_confirmed_residual = coord.confirmed_unplanned_residual_since_ms().is_some();
        let has_active_passive = coord.has_active_passive_exit();
        let now = Instant::now();
        let read_at = reconcile_retry_after.unwrap_or(due);
        let mut urgent_reservice = false;
        let mut residual_retry_yield = false;
        // A retry moves the next read, never the expired submission fence.
        // Do not interrupt an already dispatched leg or its protective follow-up.
        if was_confirmed_residual || has_active_passive || (now < read_at && now >= poll_at) {
            coord.set_passive_reconcile_at(Some(due));
            let step = coord
                .step_live(clock, |_, _, ts| fx_provider(ts), blocked)
                .await;
            coord.finish_passive_checkpoint();
            poll_at = Instant::now() + Duration::from_millis(opts.poll_ms);
            match step {
                Ok(outcome) => {
                    consecutive_step_err = 0;
                    if coord.is_halted() {
                        emit_snap(&telemetry_sink, &coord, last_equity, last_avail);
                        break "coordinator_halted".to_owned();
                    }
                    let now_residual = coord.confirmed_unplanned_residual_since_ms().is_some();
                    if now_residual {
                        let made_progress = matches!(
                            outcome,
                            PairStepOutcome::SingleLegReduced { filled, .. } if filled > Decimal::ZERO
                        );
                        if !was_confirmed_residual || made_progress {
                            urgent_reservice = true;
                        } else {
                            residual_retry_yield = true;
                        }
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
                    if coord.confirmed_unplanned_residual_since_ms().is_some() {
                        residual_retry_yield = true;
                    }
                }
            }
        }

        let mut urgent_imbalance = false;
        if !(urgent_reservice || residual_retry_yield || coord.has_active_passive_exit())
            && Instant::now() >= read_at
        {
            match coord
                .reconcile_from_venues_sampled(|| clock.now_unix_ms())
                .await
            {
                Ok((pa, ha)) => {
                    reconcile_retry_after = None;
                    let anchor = crate::runtime::pair_basis_portfolio::completed_period_anchor(
                        (due - interval).into_std(),
                        opts.reconcile_interval_ms,
                        Instant::now().into_std(),
                    );
                    due = Instant::from_std(anchor) + interval;
                    consecutive_reconcile_err = 0;
                    consecutive_hard_reconcile_err = 0;
                    last_equity = pa.equity_usd + ha.equity_usd;
                    last_avail = pa.available_margin_usd + ha.available_margin_usd;
                    urgent_imbalance = coord.confirmed_unplanned_residual_since_ms().is_some();
                }
                Err(err) => {
                    consecutive_reconcile_err = consecutive_reconcile_err.saturating_add(1);
                    let err_str = format!("{err:#}");
                    let transient =
                        crate::runtime::venue_port::looks_like_transient_outage(&err_str);
                    // A mixed 401/429 counts toward the hard limit while
                    // retaining the longer retry delay required by the 429.
                    let reads =
                        err.downcast_ref::<crate::strategy::pair_basis::ReconcileReadError>();
                    let mixed_hard = reads.is_some_and(|e| {
                        e.legs.iter().flatten().any(|msg| {
                            !crate::runtime::venue_port::looks_like_transient_outage(msg)
                        })
                    });
                    // Retain only the typed per-leg categories. Neither a
                    // mixed failure nor the pair name can implicate a peer.
                    reconcile_limited = reads.map_or([false; 2], |e| {
                        e.legs.each_ref().map(|leg| {
                            leg.as_deref()
                                .is_some_and(crate::runtime::venue_port::looks_like_rate_limit)
                        })
                    });
                    if !transient || mixed_hard {
                        consecutive_hard_reconcile_err =
                            consecutive_hard_reconcile_err.saturating_add(1);
                    }
                    let retry_ms = if transient {
                        crate::runtime::venue_port::outage_backoff_ms(consecutive_reconcile_err)
                    } else {
                        crate::runtime::venue_port::transient_error_backoff_ms(
                            consecutive_reconcile_err,
                            false,
                        )
                    };
                    reconcile_retry_after = Some(Instant::now() + Duration::from_millis(retry_ms));
                    tracing::warn!(
                        pair_id = %cfg.pair_id,
                        consecutive_reconcile_err,
                        consecutive_hard_reconcile_err,
                        transient_outage = transient,
                        retry_ms,
                        error = %err_str,
                        "periodic account reconciliation failed"
                    );
                    if coord.is_halted()
                        || consecutive_hard_reconcile_err >= MAX_CONSECUTIVE_RECONCILE_FAILURES
                        || consecutive_reconcile_err >= MAX_CONSECUTIVE_TRANSIENT_RECONCILE_FAILURES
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

        if urgent_reservice || urgent_imbalance {
            continue;
        }
        let wake = if residual_retry_yield {
            Instant::now() + Duration::from_millis(opts.poll_ms.min(5))
        } else if let Some(p_wake) = coord.next_passive_wake_at() {
            poll_at.min(Instant::from_std(p_wake))
        } else {
            poll_at.min(reconcile_retry_after.unwrap_or(due))
        };
        while !shutdown.is_triggered() && Instant::now() < wake {
            tokio::time::sleep_until(wake.min(Instant::now() + Duration::from_millis(50))).await;
        }
    };

    // Gracefully flatten non-halted live legs, then enforce fail-closed shutdown verification.
    let mut budget = crate::strategy::pair_basis::ShutdownBudget::new(shutdown.shutdown_start());
    // Latch an active reconciliation throttle before even the first cancel.
    // A completed retry clears reconcile_retry_after. During shutdown the
    // shared family fence cannot expire or be released by a timer.
    if reconcile_retry_after.is_some_and(|until| Instant::now() < until) {
        for (venue, limited) in [cfg.primary.venue, cfg.hedge.venue]
            .into_iter()
            .zip(reconcile_limited)
        {
            if limited {
                budget.rate_limited(venue);
            }
        }
    }
    coord.inherit_passive_limits(&mut budget);
    if coord.has_active_passive_exit()
        && let Err(err) = coord
            .drain_active_passive_exit_for_shutdown_in(
                &|| clock.now_unix_ms(),
                budget.write_until,
                &mut budget,
            )
            .await
    {
        tracing::warn!(
            pair_id = %cfg.pair_id,
            error = %err,
            "pair_basis passive exit pre-shutdown drain failed; proceeding fail-closed"
        );
    }
    if let Err(err) = coord
        .flatten_for_shutdown_in(clock.now_unix_ms(), &mut budget)
        .await
    {
        tracing::warn!(
            pair_id = %cfg.pair_id,
            error = %err,
            "pair_basis shutdown flatten error; proceeding to fail-closed verification"
        );
    }
    let shutdown_res = if std::time::Instant::now() >= budget.verify_until {
        Err(anyhow::anyhow!("shutdown verification deadline"))
    } else {
        tokio::time::timeout_at(
            budget.verify_until.into(),
            verify_single_after_shutdown(&mut coord, || clock.now_unix_ms(), &mut budget),
        )
        .await
        .context("shutdown verification deadline")
        .and_then(|r| r)
    };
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

/// Read-only single-pair preflight, with the same history checks as startup.
pub async fn run_canary_preflight(
    cfg: PairBasisConfig,
    env_files: &[String],
    state_dir: Option<&Path>,
) -> Result<serde_json::Value> {
    use crate::runtime::venue_port::live::{connect_live_port, validate_hl_entry_leverage};
    let audit = cfg.validate()?;
    let scope = OrderIdentityScope::single();
    let history = state_dir
        .map(|root| read_history(root, scope, std::iter::once(&cfg), false))
        .transpose()?;
    let env_map = load_env_files(env_files)?;
    let now_ms = now_unix_ms();
    let (p_port, h_port) = tokio::try_join!(
        connect_live_port(
            cfg.primary.clone(),
            &env_map,
            None,
            cfg.max_book_age_ms,
            false
        ),
        connect_live_port(
            cfg.hedge.clone(),
            &env_map,
            None,
            cfg.max_book_age_ms,
            false
        ),
    )?;
    if let Some(history) = history {
        history.check_venue(
            &cfg,
            &scope.namespace(&cfg).session_venue([&p_port, &h_port]),
        )?;
    }
    let ports = [(&cfg.primary, &p_port), (&cfg.hedge, &h_port)];
    validate_live_ports_hl_safety(&ports)?;
    let leverage_error = validate_hl_entry_leverage(&ports)
        .await
        .err()
        .map(|err| err.to_string());
    let (p_acct, h_acct, p_book, h_book) = tokio::try_join!(
        p_port.fetch_account(now_ms),
        h_port.fetch_account(now_ms),
        p_port.fetch_book(now_ms),
        h_port.fetch_book(now_ms),
    )?;
    let ready = leverage_error.is_none()
        && p_port.has_signer()
        && h_port.has_signer()
        && p_acct.open_orders_count == 0
        && h_acct.open_orders_count == 0
        && p_acct.position_qty.is_zero()
        && h_acct.position_qty.is_zero();
    let summary = serde_json::json!({
        "preflight": if ready { "OK" } else { "NOT_READY" },
        "hl_entry_leverage_error": leverage_error,
        "pair_id": cfg.pair_id,
        "audit": audit,
        "primary": {
            "venue": cfg.primary.venue.as_str(),
            "market": cfg.primary.market,
            "signer_ready": p_port.has_signer(),
            "equity_usd": p_acct.equity_usd,
            "available_margin_usd": p_acct.available_margin_usd,
            "position_qty": p_acct.position_qty.to_string(),
            "open_orders_count": p_acct.open_orders_count,
            "bid_px": p_book.bid_px.to_string(),
            "ask_px": p_book.ask_px.to_string(),
        },
        "hedge": {
            "venue": cfg.hedge.venue.as_str(),
            "market": cfg.hedge.market,
            "signer_ready": h_port.has_signer(),
            "equity_usd": h_acct.equity_usd,
            "available_margin_usd": h_acct.available_margin_usd,
            "position_qty": h_acct.position_qty.to_string(),
            "open_orders_count": h_acct.open_orders_count,
            "bid_px": h_book.bid_px.to_string(),
            "ask_px": h_book.ask_px.to_string(),
        },
        "ready_for_live_execution": ready,
    });
    Ok(summary)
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
        crate::runtime::pair_basis_locks::check_live_state_dir(&opts.state_dir)?;
    }
    let env_map = load_env_files(&opts.env_files)?;
    let require_signer = !cfg.dry_run;
    let (p_port, h_port) = connect_live_pair(&cfg, &env_map, require_signer).await?;
    validate_live_ports_hl_safety(&[(&cfg.primary, &p_port), (&cfg.hedge, &h_port)])?;

    let _accounts = if require_signer {
        let guards = crate::runtime::pair_basis_locks::lock_live([&p_port, &h_port])?;
        crate::runtime::venue_port::live::validate_hl_entry_leverage(&[
            (&cfg.primary, &p_port),
            (&cfg.hedge, &h_port),
        ])
        .await?;
        Some(guards)
    } else {
        None
    };
    let peg_rx = if audit.requires_cross_stablecoin_peg {
        let initial = pegs::probe_once(true, PEG_MAX_FUTURE_SKEW_MS, &SystemClock).await?;
        Some(pegs::start_feed_seeded(
            initial,
            PEG_MAX_FUTURE_SKEW_MS,
            SystemClock,
        )?)
    } else {
        None
    };

    let primary_ccy = audit.primary_settlement.clone();
    let hedge_ccy = audit.hedge_settlement.clone();
    let max_fx_age = cfg.cross_stablecoin_max_fx_age_ms;

    let shutdown = ShutdownLatch::new();
    let sig_handle = shutdown.install_signal_handlers()?;
    let res = run_guarded_pair_loop(cfg, p_port, h_port, &opts, shutdown, move |now_ms| {
        pegs::current_fx_quote(
            peg_rx.as_ref()?,
            &primary_ccy,
            &hedge_ccy,
            now_ms,
            max_fx_age,
            PEG_MAX_FUTURE_SKEW_MS,
        )
    })
    .await;
    sig_handle.abort();
    res
}
