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
pub(super) use reconcile::{completed_period_anchor, verify_single_after_shutdown};
#[path = "pair_basis_recovery.rs"]
pub(crate) mod recovery;
#[path = "pair_basis_portfolio_shadow.rs"]
pub(crate) mod shadow;
#[path = "pair_basis_portfolio_startup.rs"]
mod startup;
#[path = "pair_basis_portfolio_telemetry.rs"]
mod telemetry;
#[path = "pair_basis_portfolio_types.rs"]
mod types;

pub use config::{PairPortfolioConfig, PairPortfolioSlotOverride, PortfolioNotionalCapBasis};
pub use flatten::{
    FlattenLegReport, FlattenSlotReport, PairPortfolioFlattenOptions, PortfolioFlattenReport,
    run_portfolio_flatten_once, run_portfolio_flatten_with_ports, run_single_flatten_once,
};
use rust_decimal::prelude::ToPrimitive;
pub use shadow::{
    PortfolioShadowReport, PortfolioShadowSlotReport, ShadowOptions, SingleShadowReport,
    run_portfolio_shadow, run_portfolio_shadow_with_options, run_single_shadow_with_options,
};
pub use types::{
    PortfolioLiveSessionReport, PortfolioLiveSlotReport, PortfolioLoopPolicy, PortfolioRiskCaps,
};

pub(crate) use telemetry::SiblingBudgetSnapshot;
#[cfg(test)]
pub(crate) use telemetry::{portfolio_notional_entry_block_reason, prioritize_slot_indices};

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
use crate::strategy::pair_basis::{
    FxQuote, OrderIdentityScope, PairBasisConfig, PairBasisCoordinator, PairBasisMetrics,
    PairStepOutcome,
};
use aleph_domain::{Clock, JournalNs, SystemClock};
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Context, Result, bail, ensure};
pub(crate) use config::sanitize_id;
use config::shm_config;
use rust_decimal::Decimal;
use std::time::{Duration, Instant};

const MAX_CONSECUTIVE_RECONCILE_FAILURES: u32 = 3;
const MAX_CONSECUTIVE_TRANSIENT_RECONCILE_FAILURES: u32 = 14;
const MAX_CONSECUTIVE_STEP_FAILURES: u32 = 10;
const PEG_MAX_FUTURE_SKEW_MS: u64 = 5_000;

pub(crate) fn build_shm_ports(cfg: &PairBasisConfig) -> (Option<ShmBookPort>, Option<ShmBookPort>) {
    let Some(shm_cfg) = shm_config(cfg) else {
        return (None, None);
    };
    let (p_ex, h_ex) = (shm_cfg.primary_exchange_id, shm_cfg.hedge_exchange_id);
    let Ok(Some(feed)) = SharedShmFeedHandle::open(&shm_cfg) else {
        return (None, None);
    };
    let p = ShmBookPort::from_shared_feed(cfg.primary.clone(), p_ex, feed.clone())
        .ok()
        .map(|s| s.with_freshness(cfg.max_book_age_ms, cfg.max_venue_clock_skew_ms));
    let h = ShmBookPort::from_shared_feed(cfg.hedge.clone(), h_ex, feed)
        .ok()
        .map(|s| s.with_freshness(cfg.max_book_age_ms, cfg.max_venue_clock_skew_ms));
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

#[cfg(test)]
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
    fx_provider: F,
) -> Result<PortfolioLiveSessionReport>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
{
    run_guarded_portfolio_loop_with_policy(
        portfolio_id,
        caps,
        PortfolioLoopPolicy::default(),
        slots,
        opts,
        shutdown,
        drain,
        fx_provider,
    )
    .await
}

/// Exchange-agnostic guarded portfolio loop honoring [`PortfolioLoopPolicy`] (`TwoLegGross` vs
/// `LegacyOneSide` aggregate notional accounting).
#[allow(clippy::too_many_arguments)]
pub async fn run_guarded_portfolio_loop_with_policy<P, H, F>(
    portfolio_id: &str,
    caps: PortfolioRiskCaps,
    policy: PortfolioLoopPolicy,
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
    let mut telemetry =
        telemetry::PortfolioTelemetry::prepare_from_slots(&safe_portfolio, start_ms, &slots);
    let expected_pair_count = slots.len();
    let mut ready = Vec::with_capacity(expected_pair_count);
    let mut portfolio_dl_limit_pct = f64::INFINITY;
    let account_fence = Instant::now();
    for (cfg, primary, hedge) in slots {
        cfg.validate()?;
        let safe_pair = sanitize_id(&cfg.pair_id)?;
        let journal_path = opts.state_dir.join(format!("{safe_pair}.journal.jsonl"));
        let Some(acct_res) = ShutdownLatch::run_cancelable(
            &[&shutdown, &drain],
            startup::flat_accounts(&cfg, &primary, &hedge, account_fence),
        )
        .await
        else {
            break;
        };
        let (p_acct, h_acct) = acct_res?;
        telemetry.record_venue_account(cfg.primary.venue.as_str(), &p_acct);
        telemetry.record_venue_account(cfg.hedge.venue.as_str(), &h_acct);
        portfolio_dl_limit_pct = portfolio_dl_limit_pct.min(cfg.daily_loss_limit_pct);
        ready.push((cfg, primary, hedge, p_acct, h_acct, journal_path));
    }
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
        let full_flat = expected_pair_count > 0 && pairs.len() == expected_pair_count;
        return Ok(PortfolioLiveSessionReport {
            portfolio_id: portfolio_id.to_owned(),
            dry_run: !any_live,
            expected_pair_count,
            pair_count: pairs.len(),
            session_started: false,
            portfolio_max_notional_usd,
            stop_reason: if shutdown.is_triggered() {
                "startup_cancelled_shutdown"
            } else {
                "startup_cancelled_drain"
            }
            .to_owned(),
            all_clean_shutdown_verified: false,
            full_portfolio_flat_verified: full_flat,
            pairs,
        });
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
    // A later lock, cash-guard, or coordinator construction error must leave no open session.
    let mut coords = startup::build_portfolio_coordinators(
        ready,
        &opts.state_dir,
        &history,
        &telemetry,
        today,
        scope,
    )?;
    startup::start_sessions(&mut coords, &shutdown, &drain).await?;
    telemetry.open_session();
    telemetry.set_daily_loss_snapshot(portfolio_daily_loss.snapshot());
    telemetry.emit_snapshot_now(&coords);

    let started = Instant::now();
    let mut last_reconcile = started;
    let mut last_heartbeat = started;
    let mut reconcile_err_streak = reconcile::ReconcileErrorStreak::default();
    let mut consecutive_step_err = 0_u32;
    let mut slot_retry_after_ms = vec![0_u64; coords.len()];
    let mut reconcile_sweep = reconcile::ReconcileSweepState::with_initial_fence(account_fence);
    let mut drain_logged = false;
    let mut pass = telemetry::SlotPass::new(coords.len());
    let interval = Duration::from_millis(opts.reconcile_interval_ms);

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
            && !coords
                .iter()
                .any(PairBasisCoordinator::has_pending_position_confirmation)
            && !coords
                .iter()
                .any(PairBasisCoordinator::has_active_passive_exit)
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
        let due = reconcile_sweep.checkpoint_at(telemetry.checkpoint_at(
            &coords,
            last_reconcile,
            interval,
            now_ms,
        ));

        // Prioritize open positions (exits/reduces) first, then budget-eligible flat slots by net edge.
        let budget = telemetry.ranking_budget(
            &coords,
            &portfolio_daily_loss,
            caps,
            policy.notional_cap_basis,
            &slot_retry_after_ms,
        );
        let order = pass.order_with_budget(&coords, now_ms, &mut fx_provider, Some(budget));

        let any_confirmed_residual = reconcile::has_confirmed_residual(&coords);
        let mut tick_ran_any_slot = false;
        let mut tick_had_err = false;
        let mut tick_systemic_err = false;
        let mut tick_rate_limited = false;
        let mut tick_transient_outage = false;
        let mut halted_reason: Option<String> = None;
        let mut urgent_reservice = false;
        let mut residual_retry_yield = false;
        let mut yield_to_sweep = false;
        for idx in order {
            let is_confirmed_residual = coords[idx]
                .confirmed_unplanned_residual_since_ms()
                .is_some();
            let is_active_passive = coords[idx].has_active_passive_exit();
            if (any_confirmed_residual || urgent_reservice || sweep_active)
                && !is_confirmed_residual
            {
                break;
            }
            if shutdown.is_triggered() {
                break;
            }
            if !is_confirmed_residual && !is_active_passive {
                if pass.visited(idx) {
                    continue;
                }
                if Instant::now() >= due {
                    yield_to_sweep = true;
                    break;
                }
                pass.visit(idx);
            }
            let now_ms = SystemClock.now_unix_ms();
            if now_ms < slot_retry_after_ms[idx] {
                continue;
            }
            tick_ran_any_slot = true;
            let cfg = coords[idx].config();
            let clip = cfg.clip_usd;
            let min_entry_usd = cfg
                .primary
                .min_order_notional_usd
                .max(cfg.hedge.min_order_notional_usd);
            let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
            let siblings = SiblingBudgetSnapshot::capture(&coords, idx, p_venue, h_venue);
            let eff_portfolio_equity = telemetry.effective_equity_usd(&coords);
            let mut last_eff_clip = clip;
            let cooled = |ts| {
                telemetry.venue_in_cooldown(p_venue, ts) || telemetry.venue_in_cooldown(h_venue, ts)
            };
            let gate = |ts, slot_val| {
                use crate::strategy::pair_basis::EntryGateDecision as D;
                let pre = if shutdown.is_triggered() {
                    Some("shutdown_signal")
                } else if drain.is_triggered() {
                    Some("drain_signal")
                } else if opts
                    .max_duration_secs
                    .is_some_and(|s| started.elapsed() >= Duration::from_secs(s))
                {
                    Some("max_duration_elapsed")
                } else if cooled(ts) {
                    Some("venue_cooldown")
                } else if sweep_active {
                    Some("reconcile_sweep_in_progress")
                } else if siblings.pending_position_confirmation {
                    Some("pending_position_confirmation")
                } else if siblings.confirmed_unplanned_residual {
                    Some("sibling_unplanned_residual")
                } else if portfolio_daily_loss
                    .would_breach(eff_portfolio_equity, utc_day_from_ms(ts))
                {
                    Some("portfolio_daily_loss_halt")
                } else {
                    None
                };
                if let Some(reason) = pre {
                    return D::Block(reason);
                }
                let dec = telemetry.resolve_entry_budget_with_extra_margin(
                    siblings,
                    slot_val,
                    ts,
                    clip,
                    min_entry_usd,
                    (p_venue, h_venue),
                    (0.0, 0.0),
                    caps,
                    policy.notional_cap_basis,
                );
                if let D::AllowCapped(c) = dec {
                    last_eff_clip = c;
                }
                dec
            };
            coords[idx].set_passive_reconcile_at(Some(due.into()));
            let step = coords[idx]
                .step_live_with_entry_gate(
                    &SystemClock,
                    &mut fx_provider,
                    Some(&portfolio_daily_loss),
                    gate,
                )
                .await;
            let truncated = coords[idx].finish_passive_checkpoint();
            reconcile_sweep.record_passive_end(truncated, due, last_reconcile, interval);
            match step {
                Ok(outcome) => {
                    telemetry.record_step_outcome(&coords[idx], &outcome);
                    if let PairStepOutcome::PairedExecuted {
                        kind,
                        first_leg,
                        first_filled,
                        second_filled,
                        first_avg_px,
                        second_avg_px,
                        ..
                    } = &outcome
                    {
                        let lev = caps.max_venue_leverage.max(1.0);
                        let leg_margin = |qty: Decimal, px: Option<Decimal>| -> f64 {
                            let ntl = px
                                .and_then(|p| (qty.abs() * p).to_f64())
                                .filter(|v| v.is_finite() && *v > 0.0)
                                .unwrap_or(last_eff_clip);
                            ntl / lev
                        };
                        let m1 = leg_margin(*first_filled, *first_avg_px);
                        let m2 = leg_margin(*second_filled, *second_avg_px);
                        let (v1, v2) = match first_leg {
                            crate::runtime::venue_port::LegRole::Primary => (p_venue, h_venue),
                            crate::runtime::venue_port::LegRole::Hedge => (h_venue, p_venue),
                        };
                        if *kind == "enter" {
                            telemetry.record_intra_window_margin_entry(v1, m1);
                            telemetry.record_intra_window_margin_entry(v2, m2);
                        } else if *kind == "exit" {
                            telemetry.release_intra_window_margin_exit(v1, m1);
                            telemetry.release_intra_window_margin_exit(v2, m2);
                        }
                    }
                    if matches!(&outcome, PairStepOutcome::Hold { reason } if reason == "reconcile_due")
                    {
                        pass.defer_once(idx);
                        yield_to_sweep = true;
                        break;
                    }
                    if coords[idx].is_halted() {
                        halted_reason = Some(format!(
                            "coordinator_halted:{}",
                            coords[idx].config().pair_id
                        ));
                        break;
                    }
                    if coords[idx]
                        .confirmed_unplanned_residual_since_ms()
                        .is_some()
                    {
                        slot_retry_after_ms[idx] = 0;
                        let made_progress = matches!(
                            outcome,
                            PairStepOutcome::SingleLegReduced { filled, .. } if filled > Decimal::ZERO
                        );
                        if !is_confirmed_residual || made_progress {
                            urgent_reservice = true;
                            if !is_confirmed_residual {
                                break;
                            }
                        } else {
                            residual_retry_yield = true;
                        }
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
                    tick_transient_outage |= telemetry::looks_like_transient_outage(&err_str);
                    let venue_bo = telemetry.record_pair_error(p_venue, h_venue, &err_str, now_ms);
                    let still_residual = coords[idx]
                        .confirmed_unplanned_residual_since_ms()
                        .is_some();
                    slot_retry_after_ms[idx] =
                        now_ms.saturating_add(venue_bo.min(if still_residual { 5 } else { 1_000 }));
                    if still_residual {
                        residual_retry_yield = true;
                    }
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
                extra_backoff_ms = if tick_transient_outage {
                    telemetry::outage_backoff_ms(consecutive_step_err)
                } else {
                    telemetry::transient_error_backoff_ms(consecutive_step_err, tick_rate_limited)
                };
            }
        } else if !tick_had_err && tick_ran_any_slot {
            consecutive_step_err = 0;
        }

        let any_residual_now = reconcile::has_confirmed_residual(&coords);
        let any_active_passive_now = coords
            .iter()
            .any(PairBasisCoordinator::has_active_passive_exit);
        let rec_tick = if urgent_reservice
            || residual_retry_yield
            || any_residual_now
            || any_active_passive_now
        {
            reconcile::ReconcileLoopTick {
                urgent_imbalance: false,
                resumed_clean_completion: false,
            }
        } else {
            match reconcile::run_reconcile_if_due_with_limits(
                portfolio_id,
                &mut reconcile_sweep,
                &mut coords,
                &mut telemetry,
                &mut portfolio_daily_loss,
                &mut slot_retry_after_ms,
                &mut last_reconcile,
                opts.reconcile_interval_ms,
                &mut reconcile_err_streak,
                &mut extra_backoff_ms,
                reconcile::ReconcileFailureLimits::new(
                    MAX_CONSECUTIVE_RECONCILE_FAILURES,
                    MAX_CONSECUTIVE_TRANSIENT_RECONCILE_FAILURES,
                ),
                || SystemClock.now_unix_ms(),
                || shutdown.is_triggered(),
            )
            .await
            {
                Ok(tick) => tick,
                Err(halt_reason) => break halt_reason,
            }
        };

        if last_heartbeat.elapsed() >= Duration::from_secs(60) {
            last_heartbeat = Instant::now();
            telemetry.log_heartbeat(portfolio_id, draining, &coords);
        }
        telemetry.maybe_emit_snapshot(&coords);
        if !yield_to_sweep
            && !sweep_active
            && !any_confirmed_residual
            && !urgent_reservice
            && !any_residual_now
        {
            pass.reset();
        }
        if (yield_to_sweep && extra_backoff_ms == 0 && !any_active_passive_now)
            || urgent_reservice
            || rec_tick.urgent_imbalance
            || (reconcile_sweep.is_active() && !(residual_retry_yield || any_residual_now))
            || rec_tick.resumed_clean_completion
        {
            continue;
        }
        let sleep_ms = if residual_retry_yield || any_residual_now {
            opts.poll_ms.min(5)
        } else {
            opts.poll_ms.max(extra_backoff_ms)
        };
        let sleep = Duration::from_millis(sleep_ms);
        let deadline =
            telemetry.checkpoint_at(&coords, last_reconcile, interval, SystemClock.now_unix_ms());
        let until = if residual_retry_yield || any_residual_now {
            sleep
        } else if any_active_passive_now {
            telemetry::next_passive_wake_at(&coords).map_or(sleep, |w| {
                sleep.min(w.saturating_duration_since(Instant::now()))
            })
        } else {
            let rec_wake = reconcile_sweep
                .checkpoint_at(deadline)
                .saturating_duration_since(Instant::now());
            sleep.min(rec_wake)
        };
        telemetry::sleep_interruptible(&shutdown, until).await;
    };

    // Gracefully flatten open non-halted live slots, then enforce fail-closed shutdown verification
    // with shared-fence coalesced cancels & account snapshots across all slots.
    let observe_e4_stop = any_live && shutdown.is_triggered() && stop_reason == "shutdown_signal";
    let (slot_reports, unverified_errs) = reconcile::shutdown_and_verify_portfolio_observed(
        &mut coords,
        reconcile_sweep.last_verify_fence(),
        || SystemClock.now_unix_ms(),
        shutdown.shutdown_start(),
        Some(&telemetry),
        observe_e4_stop,
    )
    .await;
    let all_clean = unverified_errs.is_empty() && slot_reports.len() == expected_pair_count;
    reconcile::disarm_passive_dms_if_clean(&coords, all_clean).await;
    if observe_e4_stop {
        crate::order_budget::rest_load::e4_boundary(if all_clean { 2 } else { 3 });
    }
    telemetry.finish(&coords).await;
    let report = PortfolioLiveSessionReport {
        portfolio_id: portfolio_id.to_owned(),
        dry_run: !any_live,
        expected_pair_count,
        pair_count: slot_reports.len(),
        session_started: true,
        portfolio_max_notional_usd,
        stop_reason,
        all_clean_shutdown_verified: all_clean,
        full_portfolio_flat_verified: all_clean,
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
pub use startup::{
    check_pair_state_dir, run_portfolio_live_canary, run_portfolio_preflight, verify_legacy_cutover,
};

#[cfg(test)]
#[path = "pair_basis_portfolio_outage_tests.rs"]
mod outage_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_prod_readiness_tests.rs"]
mod prod_readiness_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_reconcile_cooldown_tests.rs"]
mod reconcile_cooldown_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_sweep_tests.rs"]
mod sweep_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_valuation_tests.rs"]
mod valuation_tests;
