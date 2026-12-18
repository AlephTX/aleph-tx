//! Exchange-agnostic multi-symbol portfolio runner built purely on [`VenuePort`] and
//! [`PairBasisCoordinator`].
//!
//! Runs `N` cross-venue symbol pairs (e.g., `TradeXYZ <-> Entropy`, `Arcus <-> Entropy`,
//! `BULK <-> TradeXYZ`, `Arcus <-> TradeXYZ`) in a single process sharing:
//! - Route and pair locks plus per-pair fail-closed `ExecutionJournal`s
//! - One shared `portfolio_max_notional_usd` capital ceiling (prioritizing exits over entries
//!   and clearing `in_flight` on cap-blocked entries to prevent slot deadlocks)
//! - Process-wide shared [`HyperliquidLivePort`] nonce pools & WS execution sessions per signer
//! - Shared SHM BBO/Depth feeds with automatic REST fallback.

#[path = "pair_basis_portfolio_config.rs"]
mod config;
#[path = "pair_basis_portfolio_flatten.rs"]
mod flatten;
#[path = "pair_basis_portfolio_reconcile.rs"]
mod reconcile;
#[path = "pair_basis_recovery.rs"]
pub(crate) mod recovery;
#[path = "pair_basis_portfolio_shadow.rs"]
pub(crate) mod shadow;
#[path = "pair_basis_portfolio_startup.rs"]
mod startup;
#[path = "pair_basis_portfolio_telemetry.rs"]
mod telemetry;

pub use config::{PairPortfolioConfig, PairPortfolioSlotOverride};
pub use flatten::{
    FlattenLegReport, FlattenSlotReport, PairPortfolioFlattenOptions, PortfolioFlattenReport,
    run_portfolio_flatten_once, run_portfolio_flatten_with_ports, run_single_flatten_once,
};
pub use shadow::{
    PortfolioShadowReport, PortfolioShadowSlotReport, ShadowOptions, SingleShadowReport,
    run_portfolio_shadow, run_portfolio_shadow_with_options, run_single_shadow_with_options,
};

pub(crate) use telemetry::{SiblingBudgetSnapshot, portfolio_notional_entry_block_reason};

use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::app_harness::{ProcessLockGuard, ShutdownLatch};
use crate::runtime::pair_basis_runner::PairBasisRunOptions;
use crate::runtime::panic_guard::LivePanicHookGuard;
use crate::runtime::runners::arcus_xyz::pegs;
use crate::runtime::venue_port::VenuePort;
use crate::runtime::venue_port::adapters::{HybridBookPort, SharedShmFeedHandle, ShmBookPort};
use crate::runtime::venue_port::live::{
    LiveVenuePort, connect_live_port, load_env_files, validate_live_ports_hl_safety,
};
use crate::shm_book::ShmPairFeedConfig;
use crate::strategy::pair_basis::{
    FxQuote, OrderIdentityScope, PairBasisConfig, PairBasisCoordinator, PairBasisMetrics,
    PairStepOutcome,
};
use aleph_domain::{Clock, JournalNs, SystemClock};
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Context, Result, bail, ensure};
pub(crate) use config::sanitize_id;
use rust_decimal::Decimal;
use serde::Serialize;
use std::time::{Duration, Instant};

const MAX_CONSECUTIVE_RECONCILE_FAILURES: u32 = 3;
const MAX_CONSECUTIVE_STEP_FAILURES: u32 = 10;
const PEG_MAX_FUTURE_SKEW_MS: u64 = 5_000;

pub(crate) fn build_shm_ports(cfg: &PairBasisConfig) -> (Option<ShmBookPort>, Option<ShmBookPort>) {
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

/// Build SHM-first + public-REST fallback book ports using the single shared SHM initializer.
pub(crate) fn build_hybrid_book_ports(
    cfg: &PairBasisConfig,
) -> Result<(HybridBookPort, HybridBookPort)> {
    let (p_shm, h_shm) = build_shm_ports(cfg);
    let p_port = HybridBookPort::new(cfg.primary.clone(), p_shm, cfg.max_book_age_ms)?;
    let h_port = HybridBookPort::new(cfg.hedge.clone(), h_shm, cfg.max_book_age_ms)?;
    Ok((p_port, h_port))
}

pub(crate) async fn connect_live_pair(
    cfg: &PairBasisConfig,
    env: &std::collections::BTreeMap<String, String>,
    require_signer: bool,
) -> Result<(LiveVenuePort, LiveVenuePort)> {
    let (p, h) = build_shm_ports(cfg);
    let age = cfg.max_book_age_ms;
    tokio::try_join!(
        connect_live_port(cfg.primary.clone(), env, p, age, require_signer),
        connect_live_port(cfg.hedge.clone(), env, h, age, require_signer),
    )
}

/// Deterministic summary for one slot inside a guarded portfolio session.
#[derive(Debug, Clone, Serialize)]
pub struct PortfolioLiveSlotReport {
    pub pair_id: String,
    pub final_primary_position: String,
    pub final_hedge_position: String,
    pub clean_shutdown_verified: bool,
    pub metrics: PairBasisMetrics,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioLiveSessionReport {
    pub portfolio_id: String,
    pub dry_run: bool,
    pub pair_count: usize,
    pub portfolio_max_notional_usd: f64,
    pub stop_reason: String,
    pub all_clean_shutdown_verified: bool,
    pub pairs: Vec<PortfolioLiveSlotReport>,
}

/// Portfolio-wide and per-venue entry risk ceilings for [`run_guarded_portfolio_loop_with_caps`].
#[derive(Debug, Clone, Copy)]
pub struct PortfolioRiskCaps {
    pub portfolio_max_notional_usd: f64,
    pub max_venue_margin_util: f64,
    pub max_venue_leverage: f64,
}

impl PortfolioRiskCaps {
    #[must_use]
    pub fn from_max_notional(portfolio_max_notional_usd: f64) -> Self {
        Self {
            portfolio_max_notional_usd,
            max_venue_margin_util: 1.0,
            max_venue_leverage: 100.0,
        }
    }
}

/// Main and emergency journals share the pair name across portfolios, even
/// with different accounts. Hold the single-pair lock for each slot as well.
pub(crate) fn lock_journals<'a>(
    root: &std::path::Path,
    route: &str,
    pairs: impl Iterator<Item = &'a str>,
) -> Result<Vec<ProcessLockGuard>> {
    let mut ids = std::collections::BTreeSet::from([sanitize_id(route)?]);
    for pair in pairs {
        ids.insert(sanitize_id(pair)?);
    }
    ids.into_iter()
        .map(|id| {
            let path = root.join(format!("{id}.lock"));
            ensure!(!path.is_symlink(), "symlinked pair lock");
            ProcessLockGuard::acquire(path)
        })
        .collect()
}

use reconcile::clear_retry_backoff_for_confirmed_residuals;

/// Core exchange-agnostic guarded multi-symbol portfolio loop over arbitrary [`VenuePort`] pairs.
pub async fn run_guarded_portfolio_loop<P, H, F>(
    portfolio_id: &str,
    portfolio_max_notional_usd: f64,
    slots: Vec<(PairBasisConfig, P, H)>,
    opts: &PairBasisRunOptions,
    shutdown: ShutdownLatch,
    fx_provider: F,
) -> Result<PortfolioLiveSessionReport>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
{
    run_guarded_portfolio_loop_with_caps(
        portfolio_id,
        PortfolioRiskCaps::from_max_notional(portfolio_max_notional_usd),
        slots,
        opts,
        shutdown,
        fx_provider,
    )
    .await
}

/// Exchange-agnostic guarded portfolio loop enforcing both aggregate portfolio notional caps and
/// dynamic per-venue margin utilization / leverage ceilings across heterogeneous venues.
pub async fn run_guarded_portfolio_loop_with_caps<P, H, F>(
    portfolio_id: &str,
    caps: PortfolioRiskCaps,
    slots: Vec<(PairBasisConfig, P, H)>,
    opts: &PairBasisRunOptions,
    shutdown: ShutdownLatch,
    fx_provider: F,
) -> Result<PortfolioLiveSessionReport>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
{
    run_guarded_portfolio_loop_with_drain(
        portfolio_id,
        caps,
        slots,
        opts,
        shutdown,
        ShutdownLatch::new(),
        fx_provider,
    )
    .await
}

/// Exchange-agnostic guarded portfolio loop supporting both immediate `shutdown` (`SIGINT`/`SIGTERM`)
/// and graceful `drain` (`SIGUSR1`, which blocks all new entries while actively managing open slots
/// until `open_slots == 0` and then exits cleanly with verified `CleanShutdown`).
pub async fn run_guarded_portfolio_loop_with_drain<P, H, F>(
    portfolio_id: &str,
    caps: PortfolioRiskCaps,
    slots: Vec<(PairBasisConfig, P, H)>,
    opts: &PairBasisRunOptions,
    shutdown: ShutdownLatch,
    drain: ShutdownLatch,
    mut fx_provider: F,
) -> Result<PortfolioLiveSessionReport>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
{
    let safe_portfolio = sanitize_id(portfolio_id)?;
    let portfolio_max_notional_usd = caps.portfolio_max_notional_usd;
    ensure!(
        portfolio_max_notional_usd.is_finite() && portfolio_max_notional_usd > 0.0,
        "portfolio_max_notional_usd must be finite and > 0"
    );
    ensure!(
        caps.max_venue_margin_util.is_finite()
            && caps.max_venue_margin_util > 0.0
            && caps.max_venue_margin_util <= 1.0,
        "max_venue_margin_util must be in (0, 1]"
    );
    ensure!(
        caps.max_venue_leverage.is_finite() && caps.max_venue_leverage > 0.0,
        "max_venue_leverage must be finite and > 0"
    );
    ensure!(!slots.is_empty(), "portfolio must have at least 1 slot");
    ensure!(opts.poll_ms > 0, "poll_ms must be > 0");
    ensure!(
        opts.reconcile_interval_ms > 0,
        "reconcile_interval_ms must be > 0"
    );

    let scope = OrderIdentityScope::portfolio(&safe_portfolio);
    scope.check_slots(slots.iter().map(|(cfg, _, _)| cfg))?;
    let any_live = slots.iter().any(|(c, _, _)| !c.dry_run);
    if any_live {
        ensure!(
            opts.confirm_live_canary,
            "refusing live portfolio execution without --confirm-live-canary"
        );
    }

    std::fs::create_dir_all(&opts.state_dir)
        .with_context(|| format!("creating state_dir {}", opts.state_dir.display()))?;
    let _locks = lock_journals(
        &opts.state_dir,
        &safe_portfolio,
        slots.iter().map(|s| s.0.pair_id.as_str()),
    )?;
    let history = startup::read_history(&opts.state_dir, scope, slots.iter().map(|s| &s.0), false)?;
    for (cfg, p, h) in &slots {
        history.check_venue(cfg, &scope.namespace(cfg).session_venue([p, h]))?;
    }

    let start_ms = SystemClock.now_unix_ms();
    let today = utc_day_from_ms(start_ms);
    let mut telemetry = telemetry::PortfolioTelemetry::from_env(&safe_portfolio, start_ms);
    let mut ready = Vec::with_capacity(slots.len());
    let mut portfolio_dl_limit_pct = f64::INFINITY;
    let account_fence = Instant::now();
    for (cfg, primary, hedge) in slots {
        cfg.validate()?;
        let safe_pair = sanitize_id(&cfg.pair_id)?;
        let journal_path = opts.state_dir.join(format!("{safe_pair}.journal.jsonl"));
        let (p_acct, h_acct) =
            startup::flat_accounts(&cfg, &primary, &hedge, account_fence).await?;
        telemetry.record_venue_account(cfg.primary.venue.as_str(), &p_acct);
        telemetry.record_venue_account(cfg.hedge.venue.as_str(), &h_acct);
        portfolio_dl_limit_pct = portfolio_dl_limit_pct.min(cfg.daily_loss_limit_pct);
        ready.push((cfg, primary, hedge, p_acct, h_acct, journal_path));
    }
    telemetry.finalize_session_start();
    let portfolio_dl_path = opts
        .state_dir
        .join(format!("portfolio__{safe_portfolio}.daily_loss.json"));
    let mut portfolio_daily_loss = DailyLossGuard::open(
        Some(portfolio_dl_path),
        portfolio_dl_limit_pct,
        telemetry.total_equity_usd(),
        today,
    )?;
    if shutdown.is_triggered() || drain.is_triggered() {
        let pairs: Vec<_> = ready
            .into_iter()
            .map(|(cfg, _, _, p, h, _)| PortfolioLiveSlotReport {
                pair_id: cfg.pair_id,
                final_primary_position: p.position_qty.to_string(),
                final_hedge_position: h.position_qty.to_string(),
                clean_shutdown_verified: true,
                metrics: PairBasisMetrics::default(),
            })
            .collect();
        return Ok(PortfolioLiveSessionReport {
            portfolio_id: portfolio_id.to_owned(),
            dry_run: !any_live,
            pair_count: pairs.len(),
            portfolio_max_notional_usd,
            stop_reason: if shutdown.is_triggered() {
                "shutdown_signal"
            } else {
                "drain_flat_complete"
            }
            .to_owned(),
            all_clean_shutdown_verified: true,
            pairs,
        });
    }
    // A later lock or coordinator construction error must leave no open session.
    let mut coords = Vec::with_capacity(ready.len());
    for (cfg, primary, hedge, p, h, journal_path) in ready {
        let journal = ExecutionJournal::open_and_check_restart(&journal_path)?;
        coords.push(PairBasisCoordinator::new_for_portfolio(
            cfg,
            primary,
            hedge,
            p.equity_usd + h.equity_usd,
            today,
            Some(journal),
            scope,
        )?);
    }
    for coord in &coords {
        history.check_venue(coord.config(), &coord.session_venue())?;
    }
    startup::start_sessions(&mut coords, &shutdown, &drain).await?;
    telemetry.set_daily_loss_snapshot(portfolio_daily_loss.snapshot());
    telemetry.emit_snapshot_now(&coords);

    let started = Instant::now();
    let mut last_reconcile = started;
    let mut last_heartbeat = started;
    let mut consecutive_reconcile_err = 0_u32;
    let mut consecutive_step_err = 0_u32;
    let mut slot_retry_after_ms = vec![0_u64; coords.len()];
    let mut reconcile_sweep = reconcile::ReconcileSweepState::default();
    let mut drain_logged = false;

    let stop_reason = loop {
        if shutdown.is_triggered() {
            break "shutdown_signal".to_owned();
        }
        let sweep_active = reconcile_sweep.is_active();
        let draining = drain.is_triggered();
        if draining && !drain_logged {
            drain_logged = true;
            tracing::warn!(
                portfolio_id,
                "pair_basis_portfolio_drain_armed: blocking new entries until all open slots flatten naturally"
            );
        }
        if draining
            && !sweep_active
            && coords
                .iter()
                .all(|c| c.core().inv_primary().is_zero() && c.core().inv_hedge().is_zero())
        {
            break "drain_flat_complete".to_owned();
        }
        if let Some(max_secs) = opts.max_duration_secs
            && started.elapsed() >= Duration::from_secs(max_secs)
        {
            break "max_duration_elapsed".to_owned();
        }
        let now_ms = SystemClock.now_unix_ms();

        // Prioritize open positions (exits/reduces) first, then flat slots by descending net edge.
        let order = telemetry::prioritize_slot_indices(&coords, now_ms, &mut fx_provider);

        let mut tick_had_err = false;
        let mut tick_systemic_err = false;
        let mut tick_rate_limited = false;
        let mut halted_reason: Option<String> = None;
        let mut urgent_reservice = false;
        for idx in order {
            let is_confirmed_residual = coords[idx]
                .confirmed_unplanned_residual_since_ms()
                .is_some();
            if sweep_active && !is_confirmed_residual {
                // Immediately resume an interrupted reconcile sweep before stepping un-reconciled slots.
                break;
            }
            let now_ms = SystemClock.now_unix_ms();
            if now_ms < slot_retry_after_ms[idx] {
                continue;
            }
            let clip = coords[idx].config().clip_usd;
            let (p_venue, h_venue) = (
                coords[idx].config().primary.venue.as_str(),
                coords[idx].config().hedge.venue.as_str(),
            );
            let siblings = SiblingBudgetSnapshot::capture(&coords, idx, p_venue, h_venue);
            // Sibling positions and account snapshots cannot change while this slot
            // has the loop. Fold the active slot's post-book valuation into each gate check.
            let cooled = |ts| {
                telemetry.venue_in_cooldown(p_venue, ts) || telemetry.venue_in_cooldown(h_venue, ts)
            };
            let blocked = |ts, slot_val| {
                if shutdown.is_triggered() {
                    return Some("shutdown_signal");
                }
                if drain.is_triggered() {
                    return Some("drain_signal");
                }
                if opts
                    .max_duration_secs
                    .is_some_and(|s| started.elapsed() >= Duration::from_secs(s))
                {
                    return Some("max_duration_elapsed");
                }
                if cooled(ts) {
                    return Some("venue_cooldown");
                }
                if sweep_active {
                    return Some("reconcile_sweep_in_progress");
                }
                if siblings.pending_position_confirmation {
                    return Some("pending_position_confirmation");
                }
                if siblings.confirmed_unplanned_residual {
                    return Some("sibling_unplanned_residual");
                }
                if portfolio_daily_loss
                    .would_breach(telemetry.total_equity_usd(), utc_day_from_ms(ts))
                {
                    return Some("portfolio_daily_loss_halt");
                }
                let (open_valuation_window, agg_notional, p_open, h_open) =
                    siblings.with_slot(slot_val);
                let allowed = |venue, open| {
                    telemetry.venue_allows_entry(
                        venue,
                        open,
                        clip,
                        caps.max_venue_margin_util,
                        caps.max_venue_leverage,
                    )
                };
                portfolio_notional_entry_block_reason(
                    open_valuation_window,
                    ts,
                    agg_notional,
                    clip,
                    portfolio_max_notional_usd,
                    allowed(p_venue, p_open),
                    allowed(h_venue, h_open),
                )
            };
            match coords[idx]
                .step_live_with_valuation(&SystemClock, &mut fx_provider, blocked)
                .await
            {
                Ok(outcome) => {
                    telemetry.record_step_outcome(
                        &coords[idx].config().pair_id,
                        &outcome,
                        coords[idx].core().inv_primary(),
                        coords[idx].core().inv_hedge(),
                        coords[idx].open_notional_usd(),
                        coords[idx].metrics().cooldown_blocks,
                    );
                    if coords[idx].is_halted() {
                        halted_reason = Some(format!(
                            "coordinator_halted:{}",
                            coords[idx].config().pair_id
                        ));
                        break;
                    }
                    if is_confirmed_residual
                        && coords[idx]
                            .confirmed_unplanned_residual_since_ms()
                            .is_some()
                        && matches!(
                            outcome,
                            PairStepOutcome::SingleLegReduced { filled, .. } if filled > Decimal::ZERO
                        )
                    {
                        // Partial emergency reduce made progress under the 200 ms SLA; re-service immediately.
                        urgent_reservice = true;
                        break;
                    }
                }
                Err(err) => {
                    tick_had_err = true;
                    let now_ms = SystemClock.now_unix_ms();
                    if !cooled(now_ms) {
                        tick_systemic_err = true;
                    }
                    let err_str = format!("{err:#}");
                    tick_rate_limited |= telemetry::looks_like_rate_limit(&err_str);
                    let venue_bo = telemetry.record_pair_error(p_venue, h_venue, &err_str, now_ms);
                    slot_retry_after_ms[idx] = now_ms.saturating_add(venue_bo.min(1_000));
                    tracing::warn!(
                        pair_id = %coords[idx].config().pair_id,
                        venue_cooldown_ms = venue_bo,
                        error = %err_str,
                        "pair_basis_portfolio slot tick failed"
                    );
                    if coords[idx].is_halted() {
                        halted_reason = Some(format!(
                            "coordinator_halted:{}:{err_str}",
                            coords[idx].config().pair_id
                        ));
                        break;
                    }
                }
            }
        }
        if let Some(reason) = halted_reason {
            telemetry.emit_snapshot_now(&coords);
            break reason;
        }
        let mut extra_backoff_ms = 0_u64;
        let all_cooled = !telemetry.any_slot_uncooled(&coords, SystemClock.now_unix_ms());
        if tick_systemic_err || (tick_had_err && all_cooled) {
            consecutive_step_err = consecutive_step_err.saturating_add(1);
            if consecutive_step_err >= MAX_CONSECUTIVE_STEP_FAILURES {
                break "step_error_limit".to_owned();
            }
            if all_cooled {
                extra_backoff_ms =
                    telemetry::transient_error_backoff_ms(consecutive_step_err, tick_rate_limited);
            }
        } else if !tick_had_err {
            consecutive_step_err = 0;
        }

        let mut urgent_imbalance = false;
        let mut resumed_clean_completion = false;
        if !urgent_reservice
            && (reconcile_sweep.is_active()
                || last_reconcile.elapsed() >= Duration::from_millis(opts.reconcile_interval_ms))
        {
            let step = reconcile_sweep
                .advance(
                    &mut coords,
                    &mut telemetry,
                    || SystemClock.now_unix_ms(),
                    || shutdown.is_triggered(),
                )
                .await;
            urgent_imbalance = step.urgent_imbalance;
            if urgent_imbalance {
                clear_retry_backoff_for_confirmed_residuals(&coords, &mut slot_retry_after_ms);
            }
            if step.halted || coords.iter().any(PairBasisCoordinator::is_halted) {
                let err_str = step
                    .first_err
                    .unwrap_or_else(|| "coordinator_halted_during_reconcile".to_owned());
                break format!("reconcile_halt:{err_str}");
            }
            if step.completed {
                last_reconcile = Instant::now();
                let rec_now = SystemClock.now_unix_ms();
                match reconcile::handle_completed_reconcile_step(
                    portfolio_id,
                    step,
                    &coords,
                    &mut telemetry,
                    &mut portfolio_daily_loss,
                    &mut consecutive_reconcile_err,
                    &mut extra_backoff_ms,
                    rec_now,
                    MAX_CONSECUTIVE_RECONCILE_FAILURES,
                ) {
                    Ok(resumed) => resumed_clean_completion = resumed,
                    Err(halt_reason) => break halt_reason,
                }
            }
        }
        if last_heartbeat.elapsed() >= Duration::from_secs(60) {
            last_heartbeat = Instant::now();
            let open_slots = coords
                .iter()
                .filter(|c| !c.core().inv_primary().is_zero() || !c.core().inv_hedge().is_zero())
                .count();
            let open_notional_usd: f64 = coords
                .iter()
                .map(PairBasisCoordinator::open_notional_usd)
                .sum();
            let sum_u64 = |f: fn(&PairBasisMetrics) -> u64| -> u64 {
                coords.iter().map(|c| f(c.metrics())).sum()
            };
            let est_fees: f64 = coords.iter().map(|c| c.metrics().total_est_fees_usd).sum();
            tracing::info!(
                portfolio_id,
                pair_count = coords.len(),
                draining,
                open_slots,
                open_notional_usd = (open_notional_usd * 100.0).round() / 100.0,
                equity_usd = (telemetry.total_equity_usd() * 100.0).round() / 100.0,
                available_margin_usd =
                    (telemetry.total_available_margin_usd() * 100.0).round() / 100.0,
                ticks = sum_u64(|m| m.ticks),
                book_errs = sum_u64(|m| m.book_errors),
                signals_enter = sum_u64(|m| m.signals_enter),
                signals_exit = sum_u64(|m| m.signals_exit),
                executed_entries = sum_u64(|m| m.executed_entries),
                executed_exits = sum_u64(|m| m.executed_exits),
                passive_exit_fills = sum_u64(|m| m.passive_exit_fills),
                passive_exit_ioc_bypasses = sum_u64(|m| m.passive_exit_ioc_bypasses),
                timeout_exit_deferrals = sum_u64(|m| m.timeout_exit_deferrals),
                total_est_fees_usd = (est_fees * 10_000.0).round() / 10_000.0,
                orphan_unwinds = sum_u64(|m| m.orphan_unwinds),
                cooldown_blocks = sum_u64(|m| m.cooldown_blocks),
                "pair_basis_portfolio_heartbeat"
            );
        }
        telemetry.maybe_emit_snapshot(&coords);
        if urgent_reservice
            || urgent_imbalance
            || reconcile_sweep.is_active()
            || resumed_clean_completion
        {
            continue;
        }
        let sleep_ms = opts.poll_ms.max(extra_backoff_ms);
        telemetry::sleep_interruptible(&shutdown, sleep_ms).await;
    };

    // Gracefully flatten open non-halted live slots, then enforce fail-closed shutdown verification.
    let mut unverified_errs = Vec::new();
    let mut slot_reports = Vec::with_capacity(coords.len());
    for c in &mut coords {
        if let Err(err) = c.flatten_for_shutdown(SystemClock.now_unix_ms()).await {
            tracing::warn!(
                pair_id = %c.config().pair_id,
                error = %err,
                "pair_basis_portfolio shutdown flatten error; proceeding to fail-closed verification"
            );
        }
        let res = c.verify_clean_shutdown(SystemClock.now_unix_ms()).await;
        if let Err(err) = &res {
            unverified_errs.push(format!("{}: {err}", c.config().pair_id));
        }
        slot_reports.push(PortfolioLiveSlotReport {
            pair_id: c.config().pair_id.clone(),
            final_primary_position: c.core().inv_primary().to_string(),
            final_hedge_position: c.core().inv_hedge().to_string(),
            clean_shutdown_verified: res.is_ok(),
            metrics: c.metrics().clone(),
        });
    }
    let all_clean = unverified_errs.is_empty();
    telemetry.finish(&coords).await;
    let report = PortfolioLiveSessionReport {
        portfolio_id: portfolio_id.to_owned(),
        dry_run: !any_live,
        pair_count: slot_reports.len(),
        portfolio_max_notional_usd,
        stop_reason,
        all_clean_shutdown_verified: all_clean,
        pairs: slot_reports,
    };
    if !all_clean {
        bail!(
            "pair_basis portfolio {} shutdown unverified (restart blocked): {}",
            report.portfolio_id,
            unverified_errs.join("; ")
        );
    }
    Ok(report)
}

pub(crate) use startup::read_history;
pub use startup::{check_pair_state_dir, run_portfolio_preflight, verify_legacy_cutover};

/// Connect live exchange-backed [`VenuePort`] pairs and run the guarded portfolio canary loop.
pub async fn run_portfolio_live_canary(
    cfg: &PairPortfolioConfig,
    opts: PairBasisRunOptions,
) -> Result<PortfolioLiveSessionReport> {
    let expanded = cfg.expand_and_validate()?;
    let require_signer = expanded.iter().any(|(c, _)| !c.dry_run);
    if require_signer {
        ensure!(
            opts.confirm_live_canary,
            "refusing live portfolio canary without --confirm-live-canary"
        );
        crate::runtime::pair_basis_locks::check_live_state_dir(&opts.state_dir)?;
    }
    let env_map = load_env_files(&opts.env_files)?;
    let any_cross_peg = expanded
        .iter()
        .any(|(_, a)| a.requires_cross_stablecoin_peg);
    let mut connected = Vec::with_capacity(expanded.len());
    for (pcfg, _audit) in expanded {
        let (p_port, h_port) = connect_live_pair(&pcfg, &env_map, require_signer).await?;
        connected.push((pcfg, p_port, h_port));
    }
    let port_refs: Vec<_> = connected
        .iter()
        .flat_map(|(pcfg, p, h)| [(&pcfg.primary, p), (&pcfg.hedge, h)])
        .collect();
    validate_live_ports_hl_safety(&port_refs)?;
    let _accounts = if require_signer {
        let guards =
            crate::runtime::pair_basis_locks::lock_live(port_refs.iter().map(|(_, p)| *p))?;
        crate::runtime::venue_port::live::validate_hl_entry_leverage(&port_refs).await?;
        Some(guards)
    } else {
        None
    };
    let peg_rx = if any_cross_peg {
        let initial = pegs::probe_once(true, PEG_MAX_FUTURE_SKEW_MS, &SystemClock).await?;
        Some(pegs::start_feed_seeded(
            initial,
            PEG_MAX_FUTURE_SKEW_MS,
            SystemClock,
        )?)
    } else {
        None
    };
    let max_fx_age = cfg.base.cross_stablecoin_max_fx_age_ms;
    let shutdown = ShutdownLatch::new();
    let drain = ShutdownLatch::new();
    let _panic_guard = LivePanicHookGuard::install("pair_basis_portfolio", shutdown.clone());
    let sig_handle = shutdown.install_signal_handlers()?;
    let usr1_handle = drain.install_usr1_handler()?;
    let res = run_guarded_portfolio_loop_with_drain(
        &cfg.portfolio_id,
        PortfolioRiskCaps {
            portfolio_max_notional_usd: cfg.portfolio_max_notional_usd,
            max_venue_margin_util: cfg.max_venue_margin_util,
            max_venue_leverage: cfg.max_venue_leverage,
        },
        connected,
        &opts,
        shutdown,
        drain,
        move |p_ccy, h_ccy, now_ms| {
            pegs::current_fx_quote(
                peg_rx.as_ref()?,
                p_ccy,
                h_ccy,
                now_ms,
                max_fx_age,
                PEG_MAX_FUTURE_SKEW_MS,
            )
        },
    )
    .await;
    usr1_handle.abort();
    sig_handle.abort();
    res
}

#[cfg(test)]
#[path = "pair_basis_portfolio_sweep_tests.rs"]
mod sweep_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_valuation_tests.rs"]
mod valuation_tests;
