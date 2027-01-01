//! Read-only single-pair and multi-symbol SHM/REST shadow sweeps sharing the live FX rules.

#[cfg(test)]
use super::config::PortfolioNotionalCapBasis;
use super::telemetry::{
    PortfolioRotationState, PortfolioTelemetry, SiblingBudgetSnapshot, SlotPass, SlotSiblingState,
    VirtualSweepOverlay, observe_portfolio_funding_settlements, slot_effective_imr,
    slot_effective_imr_raw, uses_per_leg_venue_open,
};
use super::{
    PEG_MAX_FUTURE_SKEW_MS, PairPortfolioConfig, PortfolioLoopPolicy, PortfolioRiskCaps,
    build_hybrid_book_ports, sanitize_id,
};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::runners::arcus_xyz::pegs;
use crate::runtime::venue_port::VenuePort;
#[cfg(test)]
use crate::strategy::pair_basis::PairBasisMetrics;
use crate::strategy::pair_basis::{
    FxQuote, OrderIdentityScope, PairBasisConfig, PairBasisCoordinator, PairStepOutcome,
};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Result, ensure};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub(crate) use super::types::build_portfolio_shadow_report;
pub use super::types::{
    PortfolioShadowReport, PortfolioShadowSlotReport, ShadowOptions, SingleShadowReport,
};

fn shadow_fx_source_label(any_cross_peg: bool, assume_fx_parity: bool) -> &'static str {
    if !any_cross_peg {
        "not_required"
    } else if assume_fx_parity {
        "assumed_parity_1_to_1"
    } else {
        "public_peg_quorum"
    }
}

async fn init_shadow_fx_feed(
    any_cross_peg: bool,
    assume_fx_parity: bool,
) -> (Option<watch::Receiver<pegs::PegSnapshot>>, &'static str) {
    let label = shadow_fx_source_label(any_cross_peg, assume_fx_parity);
    if !any_cross_peg || assume_fx_parity {
        return (None, label);
    }
    let initial = match pegs::probe_once(true, PEG_MAX_FUTURE_SKEW_MS, &SystemClock).await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "shadow public FX peg probe failed; starting degraded with empty snapshot"
            );
            pegs::PegSnapshot::default()
        }
    };
    let rx = match pegs::start_feed_seeded(initial, PEG_MAX_FUTURE_SKEW_MS, SystemClock) {
        Ok(rx) => Some(rx),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "shadow public FX peg feed failed to start; blocking cross-stablecoin entries"
            );
            None
        }
    };
    (rx, label)
}

fn shadow_fx_quote(
    peg_rx: Option<&watch::Receiver<pegs::PegSnapshot>>,
    assume_fx_parity: bool,
    primary_ccy: &str,
    hedge_ccy: &str,
    now_ms: u64,
    max_fx_age_ms: u64,
) -> Option<FxQuote> {
    if assume_fx_parity {
        return Some(FxQuote::new(1.0, 1.0, now_ms));
    }
    pegs::current_fx_quote(
        peg_rx?,
        primary_ccy,
        hedge_ccy,
        now_ms,
        max_fx_age_ms,
        PEG_MAX_FUTURE_SKEW_MS,
    )
}

async fn step_shadow_coordinator<P: VenuePort, H: VenuePort, C: Clock>(
    coord: &mut PairBasisCoordinator<P, H>,
    clock: &C,
    peg_rx: Option<&watch::Receiver<pegs::PegSnapshot>>,
    assume_fx_parity: bool,
    fx_block_reasons: &mut BTreeMap<String, u64>,
    last_fx_block_reason: &mut Option<String>,
) -> Result<PairStepOutcome> {
    let max_fx_age_ms = coord.config().cross_stablecoin_max_fx_age_ms;
    let before_fx_blocks = coord.metrics().fx_blocks;
    let mut observed_fx: Option<(u64, Option<FxQuote>)> = None;
    let outcome = coord
        .step_live(
            clock,
            |p_ccy, h_ccy, decision_ms| {
                let quote = shadow_fx_quote(
                    peg_rx,
                    assume_fx_parity,
                    p_ccy,
                    h_ccy,
                    decision_ms,
                    max_fx_age_ms,
                );
                observed_fx = Some((decision_ms, quote));
                quote
            },
            |_| None,
        )
        .await?;
    if coord.metrics().fx_blocks > before_fx_blocks
        && let PairStepOutcome::Hold { reason } = &outcome
    {
        *fx_block_reasons.entry(reason.clone()).or_insert(0) += 1;
    }
    if let Some((decision_ms, fx)) = observed_fx {
        *last_fx_block_reason = coord
            .config()
            .resolve_fx(coord.audit().requires_cross_stablecoin_peg, fx, decision_ms)?
            .entry_block_reason;
    } else if !coord.audit().requires_cross_stablecoin_peg {
        *last_fx_block_reason = None;
    }
    Ok(outcome)
}

/// Read-only single-pair SHM/REST shadow sweep sharing the live FX quorum rules.
pub async fn run_single_shadow_with_options(
    cfg: PairBasisConfig,
    opts: ShadowOptions,
) -> Result<SingleShadowReport> {
    ensure!(opts.poll_ms > 0, "poll_ms must be > 0");
    let mut shadow_cfg = cfg;
    shadow_cfg.dry_run = true;
    let audit = shadow_cfg.validate()?;
    let (p_port, h_port) = build_hybrid_book_ports(&shadow_cfg)?;
    let start_ms = SystemClock.now_unix_ms();
    let mut coord = PairBasisCoordinator::new(
        shadow_cfg,
        p_port,
        h_port,
        1_000.0,
        utc_day_from_ms(start_ms),
        None,
    )?;
    let (peg_rx, fx_source) =
        init_shadow_fx_feed(audit.requires_cross_stablecoin_peg, opts.assume_fx_parity).await;
    let mut fx_block_reasons = BTreeMap::new();
    let mut last_fx_block_reason = None;

    let deadline = Instant::now() + Duration::from_secs(opts.duration_secs);
    while Instant::now() < deadline {
        let _ = step_shadow_coordinator(
            &mut coord,
            &SystemClock,
            peg_rx.as_ref(),
            opts.assume_fx_parity,
            &mut fx_block_reasons,
            &mut last_fx_block_reason,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(opts.poll_ms)).await;
    }

    let m = coord.metrics().clone();
    Ok(SingleShadowReport {
        pair_id: coord.config().pair_id.clone(),
        primary: format!(
            "{}:{}",
            coord.config().primary.venue,
            coord.config().primary.market
        ),
        hedge: format!(
            "{}:{}",
            coord.config().hedge.venue,
            coord.config().hedge.market
        ),
        duration_secs: opts.duration_secs,
        fx_source: fx_source.to_owned(),
        assume_fx_parity: opts.assume_fx_parity,
        valid_observations: m.valid_observations,
        readiness_eligible: !opts.assume_fx_parity && m.valid_observations > 0,
        fx_block_reasons,
        last_fx_block_reason,
        audit: coord.audit().clone(),
        metrics: m,
        primary_shm_hits: coord.primary_port().shm_hits(),
        primary_rest_fallbacks: coord.primary_port().rest_fallbacks(),
        hedge_shm_hits: coord.hedge_port().shm_hits(),
        hedge_rest_fallbacks: coord.hedge_port().rest_fallbacks(),
    })
}

/// Read-only multi-symbol SHM/REST shadow sweep using the default public peg quorum rules.
pub async fn run_portfolio_shadow(
    cfg: &PairPortfolioConfig,
    duration_secs: u64,
    poll_ms: u64,
) -> Result<PortfolioShadowReport> {
    run_portfolio_shadow_with_options(
        cfg,
        ShadowOptions {
            duration_secs,
            poll_ms,
            assume_fx_parity: false,
        },
    )
    .await
}

/// Execute one prioritized read-only portfolio shadow tick sharing the exact live
/// [`SlotPass::order_with_budget`], [`PortfolioRiskCaps`], [`PortfolioNotionalCapBasis`],
/// [`DailyLossGuard`] (with unpriced loss reserve), sibling residual/confirmation, and
/// per-venue cooldown / margin / leverage admission gates as `pair_basis_portfolio.rs`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn step_portfolio_shadow_tick<P, H, C, F>(
    coords: &mut [PairBasisCoordinator<P, H>],
    pass: &SlotPass,
    telemetry: &PortfolioTelemetry,
    daily_loss: &DailyLossGuard,
    caps: PortfolioRiskCaps,
    notional_cap_basis: PortfolioNotionalCapBasis,
    slot_retry_after_ms: &[u64],
    clock: &C,
    fx_provider: &mut F,
    slot_fx_blocks: &mut [BTreeMap<String, u64>],
    slot_last_fx_block: &mut [Option<String>],
    slot_budget_blocks: &mut [BTreeMap<String, u64>],
) -> Result<Vec<(usize, PairStepOutcome)>>
where
    P: VenuePort,
    H: VenuePort,
    C: Clock,
    F: FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
{
    step_portfolio_shadow_tick_with_policy(
        coords,
        pass,
        telemetry,
        daily_loss,
        caps,
        PortfolioLoopPolicy {
            notional_cap_basis,
            ..PortfolioLoopPolicy::default()
        },
        slot_retry_after_ms,
        clock,
        fx_provider,
        slot_fx_blocks,
        slot_last_fx_block,
        slot_budget_blocks,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn step_portfolio_shadow_tick_with_policy<P, H, C, F>(
    coords: &mut [PairBasisCoordinator<P, H>],
    pass: &SlotPass,
    telemetry: &PortfolioTelemetry,
    daily_loss: &DailyLossGuard,
    caps: PortfolioRiskCaps,
    policy: PortfolioLoopPolicy,
    slot_retry_after_ms: &[u64],
    clock: &C,
    fx_provider: &mut F,
    slot_fx_blocks: &mut [BTreeMap<String, u64>],
    slot_last_fx_block: &mut [Option<String>],
    slot_budget_blocks: &mut [BTreeMap<String, u64>],
) -> Result<Vec<(usize, PairStepOutcome)>>
where
    P: VenuePort,
    H: VenuePort,
    C: Clock,
    F: FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
{
    let mut rot_state = PortfolioRotationState::new(coords.len());
    step_portfolio_shadow_tick_with_rotation(
        coords,
        pass,
        telemetry,
        daily_loss,
        caps,
        policy,
        slot_retry_after_ms,
        &mut rot_state,
        clock,
        fx_provider,
        slot_fx_blocks,
        slot_last_fx_block,
        slot_budget_blocks,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn step_portfolio_shadow_tick_with_rotation<P, H, C, F>(
    coords: &mut [PairBasisCoordinator<P, H>],
    pass: &SlotPass,
    telemetry: &PortfolioTelemetry,
    daily_loss: &DailyLossGuard,
    caps: PortfolioRiskCaps,
    policy: PortfolioLoopPolicy,
    slot_retry_after_ms: &[u64],
    rotation_state: &mut PortfolioRotationState,
    clock: &C,
    fx_provider: &mut F,
    slot_fx_blocks: &mut [BTreeMap<String, u64>],
    slot_last_fx_block: &mut [Option<String>],
    slot_budget_blocks: &mut [BTreeMap<String, u64>],
) -> Result<Vec<(usize, PairStepOutcome)>>
where
    P: VenuePort,
    H: VenuePort,
    C: Clock,
    F: FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
{
    policy.flat_ranking_mode.validate()?;
    policy.funding_carry_ranking.validate()?;
    policy.cap_rotation.validate()?;
    let now_ms = clock.now_unix_ms();
    observe_portfolio_funding_settlements(coords, now_ms, fx_provider);
    let mut budget = telemetry.ranking_budget_with_policy(
        coords,
        daily_loss,
        caps,
        policy,
        slot_retry_after_ms,
        None,
    );
    budget.rotation_reentry_until_ms = Some(rotation_state.reentry_blocked_until_ms());
    let mut order = pass.order_with_budget(coords, now_ms, fx_provider, Some(budget));
    super::telemetry::rotation::promote_challenger_after_open_slots(
        &mut order,
        coords,
        rotation_state.active_challenger(now_ms),
    );
    let any_confirmed_residual = coords
        .iter()
        .any(|c| c.confirmed_unplanned_residual_since_ms().is_some());
    let mut rot_plan = if !any_confirmed_residual {
        rotation_state.plan_tick_plan(
            coords,
            telemetry,
            daily_loss,
            caps,
            policy,
            slot_retry_after_ms,
            now_ms,
            fx_provider,
        )
    } else {
        None
    };
    let mut sweep_mutated_for_rot = false;
    let mut virtual_agg_one_side_usd = 0.0_f64;
    let mut virtual_venue_open = BTreeMap::<&'static str, f64>::new();
    let mut virtual_venue_margin = BTreeMap::<&'static str, f64>::new();
    let mut virtual_open_pairs_delta = 0_isize;
    let mut virtual_venue_open_slots_delta = [0_isize; super::slot_caps::VENUE_SLOT_CAP_LEN];
    let mut outcomes = Vec::with_capacity(order.len());
    for pos in 0..order.len() {
        let idx = order[pos];
        let is_confirmed_residual = coords[idx]
            .confirmed_unplanned_residual_since_ms()
            .is_some();
        if any_confirmed_residual && !is_confirmed_residual {
            break;
        }
        let slot_now = clock.now_unix_ms();
        if slot_now < slot_retry_after_ms.get(idx).copied().unwrap_or(0) {
            continue;
        }
        let cfg = coords[idx].config();
        let clip = cfg.clip_usd;
        let slot_base_imr = cfg.base_imr_fraction;
        let slot_off_mult = cfg.off_hours_imr_multiplier;
        let min_entry_usd = cfg
            .primary
            .min_order_notional_usd
            .max(cfg.hedge.min_order_notional_usd);
        let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
        let per_leg = uses_per_leg_venue_open(policy.flat_ranking_mode);
        let before_open_slot = super::slot_caps::slot_counts_as_open(&coords[idx]);
        let before_sib = SlotSiblingState::capture(&coords[idx]);
        coords[idx].observe_pre_step_funding_settlements(slot_now, fx_provider);
        let mut siblings =
            SiblingBudgetSnapshot::capture_with_mode(coords, idx, p_venue, h_venue, per_leg);
        let gate_budget = telemetry.capture_active_slot_gate_budget(coords, idx, p_venue, h_venue);
        let ov = VirtualSweepOverlay {
            agg_one_side_usd: virtual_agg_one_side_usd,
            venue_open: Some(&virtual_venue_open),
            venue_margin: Some(&virtual_venue_margin),
            open_pairs_delta: virtual_open_pairs_delta,
            venue_open_slots_delta: Some(&virtual_venue_open_slots_delta),
        };
        let extra_margin = siblings.apply_virtual_overlay(ov, p_venue, h_venue);
        let before_fx_blocks = coords[idx].metrics().fx_blocks;
        let mut observed_fx: Option<(u64, Option<FxQuote>)> = None;
        let mut last_budget_block: Option<&'static str> = None;
        let slot_reentry_until = rotation_state
            .reentry_blocked_until_ms()
            .get(idx)
            .copied()
            .unwrap_or(0);
        let gate = |ts, slot_val| {
            use crate::strategy::pair_basis::EntryGateDecision as D;
            let dec = if telemetry.venue_in_cooldown(p_venue, ts)
                || telemetry.venue_in_cooldown(h_venue, ts)
            {
                D::Block("venue_cooldown")
            } else if siblings.pending_position_confirmation {
                D::Block("pending_position_confirmation")
            } else if siblings.confirmed_unplanned_residual {
                D::Block("sibling_unplanned_residual")
            } else if ts < slot_reentry_until {
                D::Block("cap_rotation_cooldown")
            } else if daily_loss.would_breach(
                gate_budget.live_effective_equity_usd(slot_val),
                utc_day_from_ms(ts),
            ) {
                D::Block("portfolio_daily_loss_halt")
            } else {
                let eff_imr = slot_effective_imr_raw(
                    slot_base_imr,
                    slot_off_mult,
                    caps.max_venue_leverage,
                    policy.flat_ranking_mode,
                    ts,
                );
                telemetry.resolve_entry_budget_with_policy_and_deductions(
                    siblings,
                    slot_val,
                    ts,
                    clip,
                    min_entry_usd,
                    (p_venue, h_venue),
                    extra_margin,
                    gate_budget.live_venue_deductions(slot_val),
                    caps,
                    policy,
                    Some(eff_imr),
                )
            };
            if let Some(reason) = dec.block_reason() {
                last_budget_block = Some(reason);
            }
            dec
        };
        let rot_ctx = super::types::RotationStepCtx {
            telemetry,
            daily_loss,
            external_daily_loss: None,
            caps,
            policy,
            slot_retry_after_ms,
            virtual_overlay: Some(ov),
        };
        let mut step_fx = |p_ccy: &str, h_ccy: &str, decision_ms: u64| {
            let quote = fx_provider(p_ccy, h_ccy, decision_ms);
            observed_fx = Some((decision_ms, quote));
            quote
        };
        let outcome = rot_ctx
            .step_slot_with_rotation(
                idx,
                &order[pos..],
                &mut sweep_mutated_for_rot,
                &mut rot_plan,
                coords,
                rotation_state,
                clock,
                None,
                &mut step_fx,
                gate,
            )
            .await?;
        let mut mutated_virtual = false;
        match outcome {
            PairStepOutcome::ShadowSignal {
                action_kind: "enter_pair_ioc",
                qty,
                ..
            } => {
                let reserved_ntl = coords[idx].estimate_shadow_signal_notional_usd(qty);
                if reserved_ntl.is_finite() && reserved_ntl > 0.0 {
                    virtual_agg_one_side_usd += reserved_ntl;
                    *virtual_venue_open.entry(p_venue).or_insert(0.0) += reserved_ntl;
                    if per_leg || h_venue != p_venue {
                        *virtual_venue_open.entry(h_venue).or_insert(0.0) += reserved_ntl;
                    }
                    let eff_imr = slot_effective_imr(
                        coords[idx].config(),
                        caps.max_venue_leverage,
                        policy.flat_ranking_mode,
                        slot_now,
                    );
                    let margin_usd = reserved_ntl * eff_imr;
                    if margin_usd.is_finite() && margin_usd > 0.0 {
                        *virtual_venue_margin.entry(p_venue).or_insert(0.0) += margin_usd;
                        *virtual_venue_margin.entry(h_venue).or_insert(0.0) += margin_usd;
                    }
                    if !before_open_slot {
                        super::slot_caps::apply_shadow_virtual_slot_delta(
                            &mut virtual_open_pairs_delta,
                            &mut virtual_venue_open_slots_delta,
                            p_venue,
                            h_venue,
                            1,
                        );
                    }
                    mutated_virtual = true;
                }
            }
            PairStepOutcome::ShadowSignal {
                action_kind: "exit_pair_ioc",
                qty,
                ..
            } => {
                mutated_virtual = super::telemetry::rotation::apply_shadow_virtual_exit_release(
                    &coords[idx],
                    telemetry,
                    qty,
                    p_venue,
                    h_venue,
                    per_leg,
                    &mut virtual_agg_one_side_usd,
                    &mut virtual_venue_open,
                    &mut virtual_venue_margin,
                    &mut virtual_open_pairs_delta,
                    &mut virtual_venue_open_slots_delta,
                );
            }
            _ => {}
        }
        rotation_state.on_shadow_slot_stepped(idx, coords, &outcome, clock.now_unix_ms());
        if let Some(reason) = last_budget_block
            && matches!(&outcome, PairStepOutcome::Hold { reason: r } if r == reason)
        {
            *slot_budget_blocks[idx]
                .entry(reason.to_owned())
                .or_insert(0) += 1;
        } else if coords[idx].metrics().fx_blocks > before_fx_blocks
            && let PairStepOutcome::Hold { reason } = &outcome
        {
            *slot_fx_blocks[idx].entry(reason.clone()).or_insert(0) += 1;
        } else if let PairStepOutcome::Hold { reason } = &outcome
            && matches!(
                reason.as_str(),
                "incomplete_cash_cycles_limit"
                    | "daily_loss_unpriced_reserve_breach"
                    | "daily_loss_intra_window_breach"
                    | "cash_guard_persist_failed"
                    | "funding_carry_edge_below_min"
            )
        {
            *slot_budget_blocks[idx].entry(reason.clone()).or_insert(0) += 1;
        }
        if let Some((decision_ms, fx)) = observed_fx {
            slot_last_fx_block[idx] = coords[idx]
                .config()
                .resolve_fx(
                    coords[idx].audit().requires_cross_stablecoin_peg,
                    fx,
                    decision_ms,
                )?
                .entry_block_reason;
        } else if !coords[idx].audit().requires_cross_stablecoin_peg {
            slot_last_fx_block[idx] = None;
        }
        outcomes.push((idx, outcome));
        if pos + 1 < order.len() {
            let rr_ms = clock.now_unix_ms();
            if mutated_virtual
                || SlotSiblingState::capture(&coords[idx]).changed_since(before_sib, rr_ms)
            {
                sweep_mutated_for_rot = true;
                let overlay = VirtualSweepOverlay {
                    agg_one_side_usd: virtual_agg_one_side_usd,
                    venue_open: Some(&virtual_venue_open),
                    venue_margin: Some(&virtual_venue_margin),
                    open_pairs_delta: virtual_open_pairs_delta,
                    venue_open_slots_delta: Some(&virtual_venue_open_slots_delta),
                };
                let mut nb = telemetry.ranking_budget_with_policy(
                    coords,
                    daily_loss,
                    caps,
                    policy,
                    slot_retry_after_ms,
                    Some(overlay),
                );
                nb.rotation_reentry_until_ms = Some(rotation_state.reentry_blocked_until_ms());
                pass.rerank_tail_with_budget(
                    &mut order[pos + 1..],
                    coords,
                    rr_ms,
                    fx_provider,
                    Some(nb),
                );
            }
            super::telemetry::rotation::promote_challenger_after_open_slots(
                &mut order[pos + 1..],
                coords,
                rotation_state.active_challenger(rr_ms),
            );
        }
    }
    Ok(outcomes)
}

/// Read-only multi-symbol SHM/REST shadow sweep with one shared public FX peg feed.
pub async fn run_portfolio_shadow_with_options(
    cfg: &PairPortfolioConfig,
    opts: ShadowOptions,
) -> Result<PortfolioShadowReport> {
    ensure!(opts.poll_ms > 0, "poll_ms must be > 0");
    let expanded = cfg.expand_and_validate()?;
    let any_cross_peg = expanded
        .iter()
        .any(|(_, audit)| audit.requires_cross_stablecoin_peg);
    let safe_portfolio = sanitize_id(&cfg.portfolio_id)?;
    let scope = OrderIdentityScope::portfolio(&safe_portfolio);
    let start_ms = SystemClock.now_unix_ms();
    let today = utc_day_from_ms(start_ms);
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: cfg.portfolio_max_notional_usd,
        max_venue_margin_util: cfg.max_venue_margin_util,
        max_venue_leverage: cfg.max_venue_leverage,
    };
    let mut coords = Vec::with_capacity(expanded.len());
    let mut portfolio_dl_limit_pct = f64::INFINITY;
    for (mut pcfg, _audit) in expanded {
        pcfg.dry_run = true;
        portfolio_dl_limit_pct = portfolio_dl_limit_pct.min(pcfg.daily_loss_limit_pct);
        let (p_port, h_port) = build_hybrid_book_ports(&pcfg)?;
        coords.push(PairBasisCoordinator::new_for_portfolio(
            pcfg, p_port, h_port, 1_000.0, today, None, scope,
        )?);
    }
    let telemetry = PortfolioTelemetry::new_shadow(&coords, caps, start_ms);
    let daily_loss = DailyLossGuard::open(
        None,
        portfolio_dl_limit_pct,
        telemetry.total_equity_usd(),
        today,
    )?;
    let pass = SlotPass::new(coords.len());
    let slot_retry_after_ms = vec![0_u64; coords.len()];
    let max_fx_age_ms = cfg.base.cross_stablecoin_max_fx_age_ms;

    let (peg_rx, fx_source) = init_shadow_fx_feed(any_cross_peg, opts.assume_fx_parity).await;
    let mut slot_fx_blocks = vec![BTreeMap::<String, u64>::new(); coords.len()];
    let mut slot_last_fx_block = vec![None::<String>; coords.len()];
    let mut slot_budget_blocks = vec![BTreeMap::<String, u64>::new(); coords.len()];
    let mut fx_provider = |p_ccy: &str, h_ccy: &str, decision_ms: u64| {
        shadow_fx_quote(
            peg_rx.as_ref(),
            opts.assume_fx_parity,
            p_ccy,
            h_ccy,
            decision_ms,
            max_fx_age_ms,
        )
    };

    let policy = PortfolioLoopPolicy {
        notional_cap_basis: cfg.notional_cap_basis,
        flat_ranking_mode: cfg.flat_ranking_mode,
        funding_carry_ranking: cfg.funding_carry_ranking,
        cap_rotation: cfg.cap_rotation,
        slot_caps: cfg.slot_caps(),
    };
    let mut rotation_state = PortfolioRotationState::new(coords.len());
    let deadline = Instant::now() + Duration::from_secs(opts.duration_secs);
    while Instant::now() < deadline {
        let _ = step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &telemetry,
            &daily_loss,
            caps,
            policy,
            &slot_retry_after_ms,
            &mut rotation_state,
            &SystemClock,
            &mut fx_provider,
            &mut slot_fx_blocks,
            &mut slot_last_fx_block,
            &mut slot_budget_blocks,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(opts.poll_ms)).await;
    }

    let mut pairs = Vec::with_capacity(coords.len());
    for (idx, c) in coords.iter().enumerate() {
        let m = c.metrics().clone();
        let best_edge_bp = if m.valid_observations > 0 {
            m.best_long_primary_edge_bp
                .max(m.best_short_primary_edge_bp)
        } else {
            0.0
        };
        pairs.push(PortfolioShadowSlotReport {
            pair_id: c.config().pair_id.clone(),
            primary: format!("{}:{}", c.config().primary.venue, c.config().primary.market),
            hedge: format!("{}:{}", c.config().hedge.venue, c.config().hedge.market),
            rt_taker_fee_bps: c.audit().roundtrip_taker_fee_bps,
            best_edge_bp,
            fx_block_reasons: slot_fx_blocks[idx].clone(),
            last_fx_block_reason: slot_last_fx_block[idx].clone(),
            budget_block_reasons: slot_budget_blocks[idx].clone(),
            metrics: m,
            primary_shm_hits: c.primary_port().shm_hits(),
            primary_rest_fallbacks: c.primary_port().rest_fallbacks(),
            hedge_shm_hits: c.hedge_port().shm_hits(),
            hedge_rest_fallbacks: c.hedge_port().rest_fallbacks(),
        });
    }
    Ok(build_portfolio_shadow_report(
        &cfg.portfolio_id,
        opts.duration_secs,
        fx_source,
        opts.assume_fx_parity,
        pairs,
    )
    .with_rotation_attribution(rotation_state.finalize_attribution(&coords)))
}

#[cfg(test)]
#[path = "pair_basis_portfolio_shadow_m14_tests.rs"]
mod m14_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_shadow_m15_tests.rs"]
mod m15_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m16_tests.rs"]
mod m16_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m18_r2_tests.rs"]
mod m18_r2_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m18_tests.rs"]
mod m18_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m19_r2_tests.rs"]
mod m19_r2_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m19_tests.rs"]
mod m19_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m20_r2_tests.rs"]
mod m20_r2_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m20_tests.rs"]
mod m20_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m22_r2_tests.rs"]
mod m22_r2_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m22_tests.rs"]
mod m22_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m23_r2_tests.rs"]
mod m23_r2_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m23_tests.rs"]
mod m23_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_m24_tests.rs"]
mod m24_tests;
#[cfg(test)]
#[path = "pair_basis_portfolio_shadow_tests.rs"]
mod tests;
