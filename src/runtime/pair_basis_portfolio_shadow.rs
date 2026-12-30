//! Read-only single-pair and multi-symbol SHM/REST shadow sweeps sharing the live FX rules.

use super::{PEG_MAX_FUTURE_SKEW_MS, PairPortfolioConfig, build_hybrid_book_ports};
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::runners::arcus_xyz::pegs;
use crate::runtime::venue_port::{PairCapabilityAudit, VenuePort};
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairBasisMetrics, PairStepOutcome,
};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Read-only shadow sweep options shared by `--shadow` and `--portfolio-shadow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowOptions {
    pub duration_secs: u64,
    pub poll_ms: u64,
    /// Explicit diagnostic-only override substituting 1:1 FX at decision time; never readiness-eligible.
    pub assume_fx_parity: bool,
}

impl Default for ShadowOptions {
    fn default() -> Self {
        Self {
            duration_secs: 15,
            poll_ms: 200,
            assume_fx_parity: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SingleShadowReport {
    pub pair_id: String,
    pub primary: String,
    pub hedge: String,
    pub duration_secs: u64,
    pub fx_source: String,
    pub assume_fx_parity: bool,
    pub valid_observations: u64,
    pub readiness_eligible: bool,
    pub fx_block_reasons: BTreeMap<String, u64>,
    pub last_fx_block_reason: Option<String>,
    pub audit: PairCapabilityAudit,
    pub metrics: PairBasisMetrics,
    pub primary_shm_hits: u64,
    pub primary_rest_fallbacks: u64,
    pub hedge_shm_hits: u64,
    pub hedge_rest_fallbacks: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioShadowSlotReport {
    pub pair_id: String,
    pub primary: String,
    pub hedge: String,
    pub rt_taker_fee_bps: f64,
    pub best_edge_bp: f64,
    pub fx_block_reasons: BTreeMap<String, u64>,
    pub last_fx_block_reason: Option<String>,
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
    pub fx_source: String,
    pub assume_fx_parity: bool,
    pub total_valid_observations: u64,
    pub readiness_eligible: bool,
    pub total_signals_enter: u64,
    pub total_fx_blocks: u64,
    pub fx_block_reasons: BTreeMap<String, u64>,
    pub total_shm_hits: u64,
    pub total_rest_fallbacks: u64,
    pub pairs: Vec<PortfolioShadowSlotReport>,
}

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

pub(crate) fn build_portfolio_shadow_report(
    portfolio_id: &str,
    duration_secs: u64,
    fx_source: &str,
    assume_fx_parity: bool,
    mut pairs: Vec<PortfolioShadowSlotReport>,
) -> PortfolioShadowReport {
    let mut total_signals_enter = 0_u64;
    let mut total_valid_observations = 0_u64;
    let mut total_fx_blocks = 0_u64;
    let mut total_fx_block_reasons = BTreeMap::<String, u64>::new();
    let mut total_shm_hits = 0_u64;
    let mut total_rest_fallbacks = 0_u64;
    for slot in &pairs {
        total_signals_enter += slot.metrics.signals_enter;
        total_valid_observations += slot.metrics.valid_observations;
        total_fx_blocks += slot.metrics.fx_blocks;
        for (reason, count) in &slot.fx_block_reasons {
            *total_fx_block_reasons.entry(reason.clone()).or_insert(0) += *count;
        }
        total_shm_hits += slot.primary_shm_hits + slot.hedge_shm_hits;
        total_rest_fallbacks += slot.primary_rest_fallbacks + slot.hedge_rest_fallbacks;
    }
    let all_slots_observed =
        !pairs.is_empty() && pairs.iter().all(|s| s.metrics.valid_observations > 0);
    pairs.sort_by(|a, b| {
        (b.metrics.valid_observations > 0)
            .cmp(&(a.metrics.valid_observations > 0))
            .then_with(|| b.best_edge_bp.total_cmp(&a.best_edge_bp))
    });
    PortfolioShadowReport {
        portfolio_id: portfolio_id.to_owned(),
        pair_count: pairs.len(),
        duration_secs,
        fx_source: fx_source.to_owned(),
        assume_fx_parity,
        total_valid_observations,
        readiness_eligible: !assume_fx_parity && all_slots_observed,
        total_signals_enter,
        total_fx_blocks,
        fx_block_reasons: total_fx_block_reasons,
        total_shm_hits,
        total_rest_fallbacks,
        pairs,
    }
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
    let start_ms = SystemClock.now_unix_ms();
    let today = utc_day_from_ms(start_ms);
    let mut coords = Vec::with_capacity(expanded.len());
    for (mut pcfg, _audit) in expanded {
        pcfg.dry_run = true;
        let (p_port, h_port) = build_hybrid_book_ports(&pcfg)?;
        coords.push(PairBasisCoordinator::new(
            pcfg, p_port, h_port, 1_000.0, today, None,
        )?);
    }

    let (peg_rx, fx_source) = init_shadow_fx_feed(any_cross_peg, opts.assume_fx_parity).await;
    let mut slot_fx_blocks = vec![BTreeMap::<String, u64>::new(); coords.len()];
    let mut slot_last_fx_block = vec![None::<String>; coords.len()];

    let deadline = Instant::now() + Duration::from_secs(opts.duration_secs);
    while Instant::now() < deadline {
        for idx in 0..coords.len() {
            let _ = step_shadow_coordinator(
                &mut coords[idx],
                &SystemClock,
                peg_rx.as_ref(),
                opts.assume_fx_parity,
                &mut slot_fx_blocks[idx],
                &mut slot_last_fx_block[idx],
            )
            .await?;
        }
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
    ))
}

#[cfg(test)]
#[path = "pair_basis_portfolio_shadow_tests.rs"]
mod tests;
