//! Exchange-agnostic multi-symbol portfolio runner built purely on [`VenuePort`] and
//! [`PairBasisCoordinator`].
//!
//! Runs `N` cross-venue symbol pairs (e.g., `TradeXYZ <-> Entropy`, `Arcus <-> Entropy`,
//! `BULK <-> TradeXYZ`, `Arcus <-> TradeXYZ`) in a single process sharing:
//! - One [`ProcessLockGuard`] and per-pair fail-closed `ExecutionJournal`s
//! - One shared `portfolio_max_notional_usd` capital ceiling (prioritizing exits over entries
//!   and clearing `in_flight` on cap-blocked entries to prevent slot deadlocks)
//! - Process-wide shared [`HyperliquidLivePort`] nonce pools & WS execution sessions per signer
//! - Shared SHM BBO/Depth feeds with automatic REST fallback.

#[path = "pair_basis_portfolio_config.rs"]
mod config;
#[path = "pair_basis_portfolio_flatten.rs"]
mod flatten;
#[path = "pair_basis_portfolio_telemetry.rs"]
mod telemetry;

pub use config::{PairPortfolioConfig, PairPortfolioSlotOverride};
pub use flatten::{
    FlattenLegReport, FlattenSlotReport, PairPortfolioFlattenOptions, PortfolioFlattenReport,
    run_portfolio_flatten_once, run_portfolio_flatten_with_ports,
};

use crate::daily_loss::utc_day_from_ms;
use crate::runtime::app_harness::{ProcessLockGuard, ShutdownLatch};
use crate::runtime::pair_basis_runner::PairBasisRunOptions;
use crate::runtime::panic_guard::LivePanicHookGuard;
use crate::runtime::runners::arcus_xyz::pegs;
use crate::runtime::venue_port::VenuePort;
use crate::runtime::venue_port::adapters::{HybridBookPort, SharedShmFeedHandle, ShmBookPort};
use crate::runtime::venue_port::live::{connect_live_port, load_env_files};
use crate::shm_book::ShmPairFeedConfig;
use crate::strategy::basis_core::session_regime_at;
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairBasisMetrics,
};
use aleph_domain::{Clock, JournalNs, SystemClock};
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Context, Result, bail, ensure};
use config::sanitize_id;
use rust_decimal::Decimal;
use serde::Serialize;
use std::time::{Duration, Instant};

const MAX_CONSECUTIVE_RECONCILE_FAILURES: u32 = 3;
const MAX_CONSECUTIVE_STEP_FAILURES: u32 = 10;
const PEG_MAX_FUTURE_SKEW_MS: u64 = 5_000;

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

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioShadowSlotReport {
    pub pair_id: String,
    pub primary: String,
    pub hedge: String,
    pub rt_taker_fee_bps: f64,
    pub best_edge_bp: f64,
    pub metrics: PairBasisMetrics,
    pub primary_shm_hits: u64,
    pub primary_rest_fallbacks: u64,
    pub hedge_shm_hits: u64,
    pub hedge_rest_fallbacks: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioShadowReport {
    pub portfolio_id: String,
    pub pair_count: usize,
    pub duration_secs: u64,
    pub total_signals_enter: u64,
    pub total_shm_hits: u64,
    pub total_rest_fallbacks: u64,
    pub pairs: Vec<PortfolioShadowSlotReport>,
}

/// Read-only multi-symbol SHM/REST shadow sweep across all configured venue pairs.
pub async fn run_portfolio_shadow(
    cfg: &PairPortfolioConfig,
    duration_secs: u64,
    poll_ms: u64,
) -> Result<PortfolioShadowReport> {
    ensure!(poll_ms > 0, "poll_ms must be > 0");
    let expanded = cfg.expand_and_validate()?;
    let start_ms = SystemClock.now_unix_ms();
    let today = utc_day_from_ms(start_ms);
    let mut coords = Vec::with_capacity(expanded.len());
    for (mut pcfg, _audit) in expanded {
        pcfg.dry_run = true;
        let (p_shm, h_shm) = build_shm_ports(&pcfg);
        let p_port = HybridBookPort::new(pcfg.primary.clone(), p_shm, pcfg.max_book_age_ms)?;
        let h_port = HybridBookPort::new(pcfg.hedge.clone(), h_shm, pcfg.max_book_age_ms)?;
        coords.push(PairBasisCoordinator::new(
            pcfg, p_port, h_port, 1_000.0, today, None,
        )?);
    }

    let deadline = Instant::now() + Duration::from_secs(duration_secs);
    while Instant::now() < deadline {
        let now_ms = SystemClock.now_unix_ms();
        let regime = session_regime_at(now_ms);
        for coord in &mut coords {
            let fx = coord
                .audit()
                .requires_cross_stablecoin_peg
                .then_some(FxQuote {
                    primary_usd: 1.0,
                    hedge_usd: 1.0,
                    observed_at_ms: now_ms,
                });
            let _ = coord.step(now_ms, fx, regime).await?;
        }
        tokio::time::sleep(Duration::from_millis(poll_ms)).await;
    }

    let mut pairs = Vec::with_capacity(coords.len());
    let mut total_signals_enter = 0_u64;
    let mut total_shm_hits = 0_u64;
    let mut total_rest_fallbacks = 0_u64;
    for c in &coords {
        let m = c.metrics().clone();
        let p_shm = c.primary_port().shm_hits();
        let p_rest = c.primary_port().rest_fallbacks();
        let h_shm = c.hedge_port().shm_hits();
        let h_rest = c.hedge_port().rest_fallbacks();
        total_signals_enter += m.signals_enter;
        total_shm_hits += p_shm + h_shm;
        total_rest_fallbacks += p_rest + h_rest;
        let best_edge_bp = m
            .best_long_primary_edge_bp
            .max(m.best_short_primary_edge_bp);
        pairs.push(PortfolioShadowSlotReport {
            pair_id: c.config().pair_id.clone(),
            primary: format!("{}:{}", c.config().primary.venue, c.config().primary.market),
            hedge: format!("{}:{}", c.config().hedge.venue, c.config().hedge.market),
            rt_taker_fee_bps: c.audit().roundtrip_taker_fee_bps,
            best_edge_bp,
            metrics: m,
            primary_shm_hits: p_shm,
            primary_rest_fallbacks: p_rest,
            hedge_shm_hits: h_shm,
            hedge_rest_fallbacks: h_rest,
        });
    }
    pairs.sort_by(|a, b| b.best_edge_bp.total_cmp(&a.best_edge_bp));
    Ok(PortfolioShadowReport {
        portfolio_id: cfg.portfolio_id.clone(),
        pair_count: pairs.len(),
        duration_secs,
        total_signals_enter,
        total_shm_hits,
        total_rest_fallbacks,
        pairs,
    })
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
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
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
    mut fx_provider: F,
) -> Result<PortfolioLiveSessionReport>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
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

    let any_live = slots.iter().any(|(c, _, _)| !c.dry_run);
    if any_live {
        ensure!(
            opts.confirm_live_canary,
            "refusing live portfolio execution without --confirm-live-canary"
        );
    }

    std::fs::create_dir_all(&opts.state_dir)
        .with_context(|| format!("creating state_dir {}", opts.state_dir.display()))?;
    let lock_path = opts.state_dir.join(format!("{safe_portfolio}.lock"));
    let _lock = ProcessLockGuard::acquire(&lock_path)?;

    let start_ms = SystemClock.now_unix_ms();
    let today = utc_day_from_ms(start_ms);
    let mut telemetry = telemetry::PortfolioTelemetry::from_env(&safe_portfolio, start_ms);
    let mut coords = Vec::with_capacity(slots.len());
    for (cfg, primary, hedge) in slots {
        let _audit = cfg.validate()?;
        let safe_pair = sanitize_id(&cfg.pair_id)?;
        let journal_path = opts.state_dir.join(format!("{safe_pair}.journal.jsonl"));
        let mut journal = ExecutionJournal::open_and_check_restart(&journal_path)?;

        let (p_acct, h_acct) = tokio::try_join!(
            primary.fetch_account(start_ms),
            hedge.fetch_account(start_ms),
        )
        .with_context(|| format!("initial account preflight failed for {}", cfg.pair_id))?;
        ensure!(
            p_acct.is_authoritative && h_acct.is_authoritative,
            "non-authoritative startup account for {}",
            cfg.pair_id
        );
        let constraints = cfg.to_leg_constraints()?;
        let dust_qty = constraints
            .primary_step_size
            .min(constraints.hedge_step_size)
            * Decimal::new(5, 1);
        ensure!(
            p_acct.open_orders_count == 0 && h_acct.open_orders_count == 0,
            "refusing startup with open orders on {}: primary={}, hedge={}",
            cfg.pair_id,
            p_acct.open_orders_count,
            h_acct.open_orders_count
        );
        ensure!(
            p_acct.position_qty.abs() <= dust_qty && h_acct.position_qty.abs() <= dust_qty,
            "refusing non-flat startup on {}: primary={}, hedge={}",
            cfg.pair_id,
            p_acct.position_qty,
            h_acct.position_qty
        );
        let init_eq = p_acct.equity_usd + h_acct.equity_usd;
        ensure!(
            init_eq.is_finite() && init_eq > 0.0,
            "initial equity must be > 0 for {}, got {init_eq}",
            cfg.pair_id
        );
        telemetry.record_venue_account(cfg.primary.venue.as_str(), &p_acct);
        telemetry.record_venue_account(cfg.hedge.venue.as_str(), &h_acct);

        journal.write_session_start(
            format!(
                "{}_{}",
                cfg.primary.venue.as_str(),
                cfg.hedge.venue.as_str()
            ),
            "track02_pair_basis_portfolio",
            cfg.pair_id.clone(),
            JournalNs(start_ms.saturating_mul(1_000_000)),
        )?;
        coords.push(PairBasisCoordinator::new(
            cfg,
            primary,
            hedge,
            init_eq,
            today,
            Some(journal),
        )?);
    }
    telemetry.finalize_session_start();
    telemetry.maybe_emit_snapshot(&coords);

    let started = Instant::now();
    let mut last_reconcile = started;
    let mut last_heartbeat = started;
    let mut consecutive_reconcile_err = 0_u32;
    let mut consecutive_step_err = 0_u32;
    let mut slot_retry_after_ms = vec![0_u64; coords.len()];

    let stop_reason = loop {
        if shutdown.is_triggered() {
            break "shutdown_signal".to_owned();
        }
        if let Some(max_secs) = opts.max_duration_secs
            && started.elapsed() >= Duration::from_secs(max_secs)
        {
            break "max_duration_elapsed".to_owned();
        }
        let now_ms = SystemClock.now_unix_ms();
        let regime = session_regime_at(now_ms);

        // Prioritize open positions (exits/reduces) first, then flat slots by descending net edge.
        let order = telemetry::prioritize_slot_indices(&coords, now_ms, &mut fx_provider);

        let mut tick_had_err = false;
        let mut tick_systemic_err = false;
        let mut tick_rate_limited = false;
        let mut halted_reason: Option<String> = None;
        for idx in order {
            if now_ms < slot_retry_after_ms[idx] {
                continue;
            }
            let agg_notional: f64 = coords
                .iter()
                .map(PairBasisCoordinator::open_notional_usd)
                .sum();
            let clip = coords[idx].config().clip_usd;
            let (p_venue, h_venue) = (
                coords[idx].config().primary.venue.as_str(),
                coords[idx].config().hedge.venue.as_str(),
            );
            let p_open = telemetry::PortfolioTelemetry::venue_open_notional_usd(&coords, p_venue);
            let h_open = telemetry::PortfolioTelemetry::venue_open_notional_usd(&coords, h_venue);
            let slot_cooled = telemetry.venue_in_cooldown(p_venue, now_ms)
                || telemetry.venue_in_cooldown(h_venue, now_ms);
            let allow_new_entry = !slot_cooled
                && agg_notional + clip <= portfolio_max_notional_usd + 1e-6
                && telemetry.venue_allows_entry(
                    p_venue,
                    p_open,
                    clip,
                    caps.max_venue_margin_util,
                    caps.max_venue_leverage,
                )
                && telemetry.venue_allows_entry(
                    h_venue,
                    h_open,
                    clip,
                    caps.max_venue_margin_util,
                    caps.max_venue_leverage,
                );
            let fx = if coords[idx].audit().requires_cross_stablecoin_peg {
                let p_ccy = coords[idx].audit().primary_settlement.clone();
                let h_ccy = coords[idx].audit().hedge_settlement.clone();
                fx_provider(&p_ccy, &h_ccy, now_ms)
            } else {
                None
            };
            match coords[idx]
                .step_with_entry_gate(now_ms, fx, regime, allow_new_entry)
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
                }
                Err(err) => {
                    tick_had_err = true;
                    if !slot_cooled {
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
                }
            }
        }
        if let Some(reason) = halted_reason {
            break reason;
        }
        let mut extra_backoff_ms = 0_u64;
        let all_cooled = !telemetry.any_slot_uncooled(&coords, now_ms);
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

        if last_reconcile.elapsed() >= Duration::from_millis(opts.reconcile_interval_ms) {
            last_reconcile = Instant::now();
            let mut rec_err = None;
            let mut rec_rate_limited = false;
            let rec_now = SystemClock.now_unix_ms();
            for c in &mut coords {
                let (pv, hv) = (
                    c.config().primary.venue.as_str(),
                    c.config().hedge.venue.as_str(),
                );
                match c.reconcile_from_venues(rec_now).await {
                    Ok((p_acct, h_acct)) => {
                        telemetry.record_venue_account(pv, &p_acct);
                        telemetry.record_venue_account(hv, &h_acct);
                        telemetry.record_venue_healthy(pv, rec_now);
                        telemetry.record_venue_healthy(hv, rec_now);
                    }
                    Err(err) => {
                        let detail = format!("{err:#}");
                        rec_rate_limited |= telemetry::looks_like_rate_limit(&detail);
                        let _ = telemetry.record_pair_error(pv, hv, &detail, rec_now);
                        if rec_err.is_none() {
                            rec_err = Some(format!("{}:{detail}", c.config().pair_id));
                        }
                    }
                }
            }
            if let Some(err_str) = rec_err {
                consecutive_reconcile_err = consecutive_reconcile_err.saturating_add(1);
                if !telemetry.any_slot_uncooled(&coords, rec_now) {
                    extra_backoff_ms = extra_backoff_ms.max(telemetry::transient_error_backoff_ms(
                        consecutive_reconcile_err,
                        rec_rate_limited,
                    ));
                }
                tracing::warn!(
                    portfolio_id,
                    consecutive_reconcile_err,
                    rate_limited = rec_rate_limited,
                    backoff_ms = extra_backoff_ms,
                    error = %err_str,
                    "pair_basis_portfolio reconcile error"
                );
                if consecutive_reconcile_err >= MAX_CONSECUTIVE_RECONCILE_FAILURES
                    || coords.iter().any(PairBasisCoordinator::is_halted)
                {
                    break format!("reconcile_halt:{err_str}");
                }
            } else {
                consecutive_reconcile_err = 0;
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
                total_est_fees_usd = (est_fees * 10_000.0).round() / 10_000.0,
                orphan_unwinds = sum_u64(|m| m.orphan_unwinds),
                cooldown_blocks = sum_u64(|m| m.cooldown_blocks),
                "pair_basis_portfolio_heartbeat"
            );
        }
        telemetry.maybe_emit_snapshot(&coords);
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

/// Live preflight across all slots in a [`PairPortfolioConfig`] (read-only).
pub async fn run_portfolio_preflight(
    cfg: &PairPortfolioConfig,
    env_files: &[String],
) -> Result<serde_json::Value> {
    let expanded = cfg.expand_and_validate()?;
    let env_map = load_env_files(env_files)?;
    let now_ms = SystemClock.now_unix_ms();
    let mut rows = Vec::with_capacity(expanded.len());
    let mut venue_equities = std::collections::BTreeMap::new();
    let mut all_ready = true;
    for (pcfg, audit) in expanded {
        let (p_shm, h_shm) = build_shm_ports(&pcfg);
        let (p_port, h_port) = tokio::try_join!(
            connect_live_port(
                pcfg.primary.clone(),
                &env_map,
                p_shm,
                pcfg.max_book_age_ms,
                false
            ),
            connect_live_port(
                pcfg.hedge.clone(),
                &env_map,
                h_shm,
                pcfg.max_book_age_ms,
                false
            ),
        )?;
        let (p_acct, h_acct, p_book, h_book) = tokio::try_join!(
            p_port.fetch_account(now_ms),
            h_port.fetch_account(now_ms),
            p_port.fetch_book(now_ms),
            h_port.fetch_book(now_ms),
        )?;
        venue_equities.insert(
            pcfg.primary.venue.as_str(),
            serde_json::json!({
                "equity_usd": p_acct.equity_usd,
                "available_margin_usd": p_acct.available_margin_usd,
                "max_notional_usd": p_acct.equity_usd * cfg.max_venue_leverage,
            }),
        );
        venue_equities.insert(
            pcfg.hedge.venue.as_str(),
            serde_json::json!({
                "equity_usd": h_acct.equity_usd,
                "available_margin_usd": h_acct.available_margin_usd,
                "max_notional_usd": h_acct.equity_usd * cfg.max_venue_leverage,
            }),
        );
        let ready = p_port.has_signer()
            && h_port.has_signer()
            && p_acct.open_orders_count == 0
            && h_acct.open_orders_count == 0
            && p_acct.position_qty.is_zero()
            && h_acct.position_qty.is_zero();
        all_ready &= ready;
        rows.push(serde_json::json!({
            "pair_id": pcfg.pair_id,
            "primary": format!("{}:{}", pcfg.primary.venue, pcfg.primary.market),
            "hedge": format!("{}:{}", pcfg.hedge.venue, pcfg.hedge.market),
            "rt_taker_fee_bps": audit.roundtrip_taker_fee_bps,
            "primary_step_size": p_port.spec().step_size.to_string(),
            "hedge_step_size": h_port.spec().step_size.to_string(),
            "primary_equity_usd": p_acct.equity_usd,
            "hedge_equity_usd": h_acct.equity_usd,
            "primary_pos": p_acct.position_qty.to_string(),
            "hedge_pos": h_acct.position_qty.to_string(),
            "primary_bid": p_book.bid_px.to_string(),
            "primary_ask": p_book.ask_px.to_string(),
            "hedge_bid": h_book.bid_px.to_string(),
            "hedge_ask": h_book.ask_px.to_string(),
            "ready": ready,
        }));
    }
    Ok(serde_json::json!({
        "preflight": if all_ready { "OK" } else { "NOT_READY" },
        "portfolio_id": cfg.portfolio_id,
        "pair_count": rows.len(),
        "portfolio_max_notional_usd": cfg.portfolio_max_notional_usd,
        "max_venue_margin_util": cfg.max_venue_margin_util,
        "max_venue_leverage": cfg.max_venue_leverage,
        "venue_equities": venue_equities,
        "ready_for_live_execution": all_ready,
        "pairs": rows,
    }))
}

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
    }
    let env_map = load_env_files(&opts.env_files)?;
    let any_cross_peg = expanded
        .iter()
        .any(|(_, a)| a.requires_cross_stablecoin_peg);
    let mut connected = Vec::with_capacity(expanded.len());
    for (pcfg, _audit) in expanded {
        let (p_shm, h_shm) = build_shm_ports(&pcfg);
        let (p_port, h_port) = tokio::try_join!(
            connect_live_port(
                pcfg.primary.clone(),
                &env_map,
                p_shm,
                pcfg.max_book_age_ms,
                require_signer
            ),
            connect_live_port(
                pcfg.hedge.clone(),
                &env_map,
                h_shm,
                pcfg.max_book_age_ms,
                require_signer
            ),
        )?;
        connected.push((pcfg, p_port, h_port));
    }
    let peg_rx = if any_cross_peg {
        let initial = pegs::probe_once(true, PEG_MAX_FUTURE_SKEW_MS, &SystemClock).await?;
        let rx = pegs::start_feed(true, PEG_MAX_FUTURE_SKEW_MS, SystemClock)?;
        Some((initial, rx))
    } else {
        None
    };
    let max_fx_age = cfg.base.cross_stablecoin_max_fx_age_ms;
    let shutdown = ShutdownLatch::new();
    let _panic_guard = LivePanicHookGuard::install("pair_basis_portfolio", shutdown.clone());
    let sig_handle = shutdown.install_signal_handlers()?;
    let res = run_guarded_portfolio_loop_with_caps(
        &cfg.portfolio_id,
        PortfolioRiskCaps {
            portfolio_max_notional_usd: cfg.portfolio_max_notional_usd,
            max_venue_margin_util: cfg.max_venue_margin_util,
            max_venue_leverage: cfg.max_venue_leverage,
        },
        connected,
        &opts,
        shutdown,
        move |p_ccy, h_ccy, now_ms| {
            let (initial, rx) = peg_rx.as_ref()?;
            let snap = *rx.borrow();
            snap.fx_quote_for(p_ccy, h_ccy, now_ms, max_fx_age, PEG_MAX_FUTURE_SKEW_MS)
                .or_else(|| {
                    initial.fx_quote_for(p_ccy, h_ccy, now_ms, max_fx_age, PEG_MAX_FUTURE_SKEW_MS)
                })
        },
    )
    .await;
    sig_handle.abort();
    res
}

#[cfg(test)]
#[path = "pair_basis_portfolio_tests.rs"]
mod tests;
