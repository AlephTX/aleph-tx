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
#[path = "pair_basis_portfolio_slot_caps.rs"]
pub(crate) mod slot_caps;
#[path = "pair_basis_portfolio_startup.rs"]
mod startup;
#[path = "pair_basis_portfolio_telemetry.rs"]
mod telemetry;
#[path = "pair_basis_portfolio_types.rs"]
mod types;

pub use config::{
    PairPortfolioConfig, PairPortfolioSlotOverride, PortfolioFlatRankingMode,
    PortfolioNotionalCapBasis,
};
pub use flatten::{
    FlattenLegReport, FlattenSlotReport, PairPortfolioFlattenOptions, PortfolioFlattenReport,
    run_portfolio_flatten_once, run_portfolio_flatten_with_ports, run_single_flatten_once,
};
pub use shadow::{
    PortfolioShadowReport, PortfolioShadowSlotReport, ShadowOptions, SingleShadowReport,
    run_portfolio_shadow, run_portfolio_shadow_with_options, run_single_shadow_with_options,
};
pub use slot_caps::PortfolioSlotCaps;
#[cfg(test)]
pub(crate) use startup::check_slot_clip_quantization;
pub use types::{
    PortfolioLiveSessionReport, PortfolioLiveSlotReport, PortfolioLoopPolicy, PortfolioRiskCaps,
};

pub(crate) use telemetry::SiblingBudgetSnapshot;
#[cfg(test)]
pub(crate) use telemetry::{portfolio_notional_entry_block_reason, prioritize_slot_indices};

use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::pair_basis_runner::PairBasisRunOptions;
use crate::runtime::panic_guard::LivePanicHookGuard;
use crate::runtime::pegs;
use crate::runtime::venue_port::VenuePort;
use crate::runtime::venue_port::live::load_env_files;
use crate::strategy::pair_basis::{
    FxQuote, HaltState, OrderIdentityScope, PairBasisConfig, PairBasisCoordinator,
    PairBasisMetrics, PairStepOutcome,
};
use aleph_domain::{Clock, JournalNs, SystemClock};
#[cfg(test)]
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

#[cfg(test)]
pub(crate) use startup::build_shm_ports;
pub(crate) use startup::{build_hybrid_book_ports, connect_live_pair, lock_journals};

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
    telemetry::validate_caps_and_policy(caps, policy)?;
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
            rotation_attribution: None,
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
    let mut rotation_state = telemetry::PortfolioRotationState::new(coords.len());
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
        telemetry::observe_portfolio_funding_settlements(&mut coords, now_ms, &mut fx_provider);
        let mut budget = telemetry.ranking_budget_with_policy(
            &coords,
            &portfolio_daily_loss,
            caps,
            policy,
            &slot_retry_after_ms,
            None,
        );
        budget.rotation_reentry_until_ms = Some(rotation_state.reentry_blocked_until_ms());
        let mut order = pass.order_with_budget(&coords, now_ms, &mut fx_provider, Some(budget));
        telemetry::rotation::promote_challenger_after_open_slots(
            &mut order,
            &coords,
            rotation_state.active_challenger(now_ms),
        );

        let any_confirmed_residual = reconcile::has_confirmed_residual(&coords);
        let mut rot_plan = if !draining && !sweep_active && !any_confirmed_residual {
            rotation_state.plan_tick_plan_with_overlay_and_allowed(
                &coords,
                &telemetry,
                &portfolio_daily_loss,
                caps,
                policy,
                &slot_retry_after_ms,
                None,
                (order.len() != coords.len()).then_some(order.as_slice()),
                now_ms,
                &mut fx_provider,
            )
        } else {
            None
        };
        let mut sweep_mutated_for_rot = false;
        let mut tick_ran_any_slot = false;
        let mut tick_had_err = false;
        let mut tick_systemic_err = false;
        let mut tick_rate_limited = false;
        let mut tick_transient_outage = false;
        let mut halted_reason: Option<String> = None;
        let mut urgent_reservice = false;
        let mut residual_retry_yield = false;
        let mut yield_to_sweep = false;
        for pos in 0..order.len() {
            let idx = order[pos];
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
            let slot_base_imr = cfg.base_imr_fraction;
            let slot_off_mult = cfg.off_hours_imr_multiplier;
            let min_entry_usd = cfg
                .primary
                .min_order_notional_usd
                .max(cfg.hedge.min_order_notional_usd);
            let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
            let per_leg = telemetry::uses_per_leg_venue_open(policy.flat_ranking_mode);
            let before_sib = telemetry::SlotSiblingState::capture(&coords[idx]);
            coords[idx].observe_pre_step_funding_settlements(now_ms, &mut fx_provider);
            let siblings =
                SiblingBudgetSnapshot::capture_with_mode(&coords, idx, p_venue, h_venue, per_leg);
            let gate_budget =
                telemetry.capture_active_slot_gate_budget(&mut coords, idx, p_venue, h_venue);
            let mut last_eff_clip = clip;
            let cooled = |ts| {
                telemetry.venue_in_cooldown(p_venue, ts) || telemetry.venue_in_cooldown(h_venue, ts)
            };
            let slot_reentry_until = rotation_state
                .reentry_blocked_until_ms()
                .get(idx)
                .copied()
                .unwrap_or(0);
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
                } else if ts < slot_reentry_until {
                    Some("cap_rotation_cooldown")
                } else if portfolio_daily_loss.would_breach(
                    gate_budget.live_effective_equity_usd(slot_val),
                    utc_day_from_ms(ts),
                ) {
                    Some("portfolio_daily_loss_halt")
                } else {
                    None
                };
                if let Some(reason) = pre {
                    return D::Block(reason);
                }
                let eff_imr = telemetry::slot_effective_imr_raw(
                    slot_base_imr,
                    slot_off_mult,
                    caps.max_venue_leverage,
                    policy.flat_ranking_mode,
                    ts,
                );
                let dec = telemetry.resolve_entry_budget_with_policy_and_deductions(
                    siblings,
                    slot_val,
                    ts,
                    clip,
                    min_entry_usd,
                    (p_venue, h_venue),
                    (0.0, 0.0),
                    gate_budget.live_venue_deductions(slot_val),
                    caps,
                    policy,
                    Some(eff_imr),
                );
                if let D::AllowCapped(c) = dec {
                    last_eff_clip = c;
                }
                dec
            };
            let rot_ctx = types::RotationStepCtx {
                telemetry: &telemetry,
                daily_loss: &portfolio_daily_loss,
                external_daily_loss: Some(&portfolio_daily_loss),
                caps,
                policy,
                slot_retry_after_ms: &slot_retry_after_ms,
                virtual_overlay: None,
            };
            let step = rot_ctx
                .step_slot_with_rotation(
                    idx,
                    &order[pos..],
                    &mut sweep_mutated_for_rot,
                    &mut rot_plan,
                    &mut coords,
                    &mut rotation_state,
                    &SystemClock,
                    Some(due.into()),
                    &mut fx_provider,
                    gate,
                )
                .await;
            let truncated = coords[idx].finish_passive_checkpoint();
            reconcile_sweep.record_passive_end(truncated, due, last_reconcile, interval);
            let should_rerank = match &step {
                Ok(outcome) => {
                    telemetry.record_step_outcome(&coords[idx], outcome);
                    telemetry.record_paired_outcome_margin(
                        outcome,
                        last_eff_clip,
                        caps.max_venue_leverage,
                        policy.flat_ranking_mode,
                        coords[idx].config(),
                        SystemClock.now_unix_ms(),
                    );
                    if matches!(outcome, PairStepOutcome::Hold { reason } if reason == "reconcile_due")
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
                            PairStepOutcome::SingleLegReduced { filled, .. } if *filled > Decimal::ZERO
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
                    !matches!(outcome, PairStepOutcome::Hold { .. })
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
                    true
                }
            };
            let rr_ms = SystemClock.now_unix_ms();
            if should_rerank
                || telemetry::SlotSiblingState::capture(&coords[idx])
                    .changed_since(before_sib, rr_ms)
            {
                sweep_mutated_for_rot = true;
            }
            rotation_state.on_slot_stepped(idx, &coords, step.as_ref().ok(), false, rr_ms);
            telemetry.maybe_rerank_live_tail_with_rotation(
                &pass,
                &mut order[pos + 1..],
                &coords,
                idx,
                before_sib,
                should_rerank,
                &portfolio_daily_loss,
                caps,
                policy,
                &slot_retry_after_ms,
                rotation_state.reentry_blocked_until_ms(),
                rotation_state.active_challenger(rr_ms),
                rr_ms,
                &mut fx_provider,
            );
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
                telemetry.set_portfolio_halt_state(HaltState::RiskFlattenAllowed);
                telemetry.emit_snapshot_now(&coords);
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
                Err(halt_reason) => {
                    if halt_reason.starts_with("reconcile_halt:") {
                        telemetry.set_portfolio_halt_state(HaltState::UncertainFailClosed);
                        telemetry.emit_snapshot_now(&coords);
                    }
                    break halt_reason;
                }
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
        expected_pair_count,
    )
    .await;
    let all_clean = unverified_errs.is_empty() && slot_reports.len() == expected_pair_count;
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
        rotation_attribution: rotation_state.finalize_attribution(&coords),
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
