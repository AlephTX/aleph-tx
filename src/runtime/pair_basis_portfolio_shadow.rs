//! Read-only multi-symbol SHM/REST shadow sweep for [`super::PairPortfolioConfig`].

use super::{PairPortfolioConfig, build_shm_ports};
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::adapters::HybridBookPort;
use crate::strategy::basis_core::session_regime_at;
use crate::strategy::pair_basis::{FxQuote, PairBasisCoordinator, PairBasisMetrics};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::time::{Duration, Instant};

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
                .then_some(FxQuote::new(1.0, 1.0, now_ms));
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
