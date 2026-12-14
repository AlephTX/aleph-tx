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

use crate::daily_loss::utc_day_from_ms;
use crate::runtime::app_harness::{ProcessLockGuard, ShutdownLatch};
use crate::runtime::pair_basis_runner::PairBasisRunOptions;
use crate::runtime::runners::arcus_xyz::pegs;
use crate::runtime::venue_port::adapters::{HybridBookPort, SharedShmFeedHandle, ShmBookPort};
use crate::runtime::venue_port::live::{connect_live_port, load_env_files};
use crate::runtime::venue_port::{PairCapabilityAudit, VenuePort};
use crate::shm_book::ShmPairFeedConfig;
use crate::strategy::basis_core::session_regime_at;
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairBasisMetrics,
};
use aleph_domain::{Clock, JournalNs, SystemClock};
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const MAX_CONSECUTIVE_RECONCILE_FAILURES: u32 = 3;
const MAX_CONSECUTIVE_STEP_FAILURES: u32 = 10;
const PEG_MAX_FUTURE_SKEW_MS: u64 = 5_000;

/// Per-symbol override inside a [`PairPortfolioConfig`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairPortfolioSlotOverride {
    pub pair_id: String,
    pub primary_market: String,
    pub hedge_market: String,
    #[serde(default)]
    pub shm_symbol_id: Option<usize>,
    #[serde(default)]
    pub entry_bp: Option<f64>,
    #[serde(default)]
    pub exit_bp: Option<f64>,
    #[serde(default)]
    pub clip_usd: Option<f64>,
    #[serde(default)]
    pub max_notional_usd: Option<f64>,
    #[serde(default)]
    pub primary_step_size: Option<Decimal>,
    #[serde(default)]
    pub hedge_step_size: Option<Decimal>,
    #[serde(default)]
    pub primary_min_order_size: Option<Decimal>,
    #[serde(default)]
    pub hedge_min_order_size: Option<Decimal>,
    #[serde(default)]
    pub primary_min_order_notional_usd: Option<f64>,
    #[serde(default)]
    pub hedge_min_order_notional_usd: Option<f64>,
}

/// Multi-symbol exchange-agnostic portfolio configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairPortfolioConfig {
    pub portfolio_id: String,
    pub portfolio_max_notional_usd: f64,
    pub base: PairBasisConfig,
    pub pairs: Vec<PairPortfolioSlotOverride>,
}

fn sanitize_id(id: &str) -> Result<String> {
    let trimmed = id.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "identifier '{id}' must contain only ASCII alphanumeric, '_' or '-'"
    );
    Ok(trimmed.to_owned())
}

impl PairPortfolioConfig {
    /// Expand and validate every symbol slot in this portfolio.
    pub fn expand_and_validate(&self) -> Result<Vec<(PairBasisConfig, PairCapabilityAudit)>> {
        let _ = sanitize_id(&self.portfolio_id)?;
        ensure!(
            self.portfolio_max_notional_usd.is_finite() && self.portfolio_max_notional_usd > 0.0,
            "portfolio_max_notional_usd must be finite and > 0"
        );
        ensure!(
            !self.pairs.is_empty(),
            "portfolio must define at least 1 pair"
        );
        let mut seen_ids = HashSet::new();
        let mut seen_markets = HashSet::new();
        let mut out = Vec::with_capacity(self.pairs.len());
        for slot in &self.pairs {
            let pid = sanitize_id(&slot.pair_id)?;
            ensure!(seen_ids.insert(pid.clone()), "duplicate pair_id '{pid}'");
            let mut cfg = self.base.clone();
            cfg.pair_id = pid;
            cfg.primary.market = slot.primary_market.clone();
            cfg.hedge.market = slot.hedge_market.clone();
            if let Some(sid) = slot.shm_symbol_id {
                cfg.primary.shm_symbol_id = Some(sid);
                cfg.hedge.shm_symbol_id = Some(sid);
            }
            if let Some(v) = slot.entry_bp {
                cfg.entry_bp = v;
            }
            if let Some(v) = slot.exit_bp {
                cfg.exit_bp = v;
            }
            if let Some(v) = slot.clip_usd {
                cfg.clip_usd = v;
            }
            if let Some(v) = slot.max_notional_usd {
                cfg.max_notional_usd = v;
                cfg.max_total_notional_usd = cfg.max_total_notional_usd.max(v);
            }
            if let Some(v) = slot.primary_step_size {
                cfg.primary.step_size = v;
            }
            if let Some(v) = slot.hedge_step_size {
                cfg.hedge.step_size = v;
            }
            if let Some(v) = slot.primary_min_order_size {
                cfg.primary.min_order_size = v;
            }
            if let Some(v) = slot.hedge_min_order_size {
                cfg.hedge.min_order_size = v;
            }
            if let Some(v) = slot.primary_min_order_notional_usd {
                cfg.primary.min_order_notional_usd = v;
            }
            if let Some(v) = slot.hedge_min_order_notional_usd {
                cfg.hedge.min_order_notional_usd = v;
            }
            let mkey = (
                cfg.primary.venue.as_str().to_owned(),
                cfg.primary.market.clone(),
                cfg.hedge.venue.as_str().to_owned(),
                cfg.hedge.market.clone(),
            );
            ensure!(
                seen_markets.insert(mkey.clone()),
                "duplicate venue/market pair {:?} in portfolio",
                mkey
            );
            let audit = cfg
                .validate()
                .with_context(|| format!("validating portfolio slot {}", cfg.pair_id))?;
            out.push((cfg, audit));
        }
        Ok(out)
    }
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

/// Core exchange-agnostic guarded multi-symbol portfolio loop over arbitrary [`VenuePort`] pairs.
pub async fn run_guarded_portfolio_loop<P, H, F>(
    portfolio_id: &str,
    portfolio_max_notional_usd: f64,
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
    ensure!(
        portfolio_max_notional_usd.is_finite() && portfolio_max_notional_usd > 0.0,
        "portfolio_max_notional_usd must be finite and > 0"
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

    let started = Instant::now();
    let mut last_reconcile = started;
    let mut last_heartbeat = started;
    let mut consecutive_reconcile_err = 0_u32;
    let mut consecutive_step_err = 0_u32;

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

        // Prioritize slots holding open inventory (exits/reduces) before flat entry candidates.
        let mut order: Vec<usize> = (0..coords.len()).collect();
        order.sort_by_key(|&i| {
            let open = !coords[i].core().inv_primary().is_zero()
                || !coords[i].core().inv_hedge().is_zero();
            (!open, i)
        });

        let mut tick_had_err = false;
        let mut halted_reason: Option<String> = None;
        for idx in order {
            let agg_notional: f64 = coords
                .iter()
                .map(PairBasisCoordinator::open_notional_usd)
                .sum();
            let clip = coords[idx].config().clip_usd;
            let allow_new_entry = agg_notional + clip <= portfolio_max_notional_usd + 1e-6;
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
                Ok(_) => {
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
                    tracing::warn!(
                        pair_id = %coords[idx].config().pair_id,
                        error = %err,
                        "pair_basis_portfolio slot tick failed"
                    );
                }
            }
        }
        if let Some(reason) = halted_reason {
            break reason;
        }
        if tick_had_err {
            consecutive_step_err = consecutive_step_err.saturating_add(1);
            if consecutive_step_err >= MAX_CONSECUTIVE_STEP_FAILURES {
                break "step_error_limit".to_owned();
            }
        } else {
            consecutive_step_err = 0;
        }

        if last_reconcile.elapsed() >= Duration::from_millis(opts.reconcile_interval_ms) {
            last_reconcile = Instant::now();
            let mut rec_err = None;
            for c in &mut coords {
                if let Err(err) = c.reconcile_from_venues(SystemClock.now_unix_ms()).await {
                    rec_err = Some(format!("{}:{err}", c.config().pair_id));
                    break;
                }
            }
            if let Some(err_str) = rec_err {
                consecutive_reconcile_err = consecutive_reconcile_err.saturating_add(1);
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
            let (ticks, book_errs, sig_en, sig_ex, ex_en, ex_ex, unwinds) =
                coords.iter().fold((0_u64, 0, 0, 0, 0, 0, 0), |acc, c| {
                    let m = c.metrics();
                    (
                        acc.0 + m.ticks,
                        acc.1 + m.book_errors,
                        acc.2 + m.signals_enter,
                        acc.3 + m.signals_exit,
                        acc.4 + m.executed_entries,
                        acc.5 + m.executed_exits,
                        acc.6 + m.orphan_unwinds,
                    )
                });
            tracing::info!(
                portfolio_id,
                pair_count = coords.len(),
                open_slots,
                open_notional_usd = (open_notional_usd * 100.0).round() / 100.0,
                ticks,
                book_errs,
                signals_enter = sig_en,
                signals_exit = sig_ex,
                executed_entries = ex_en,
                executed_exits = ex_ex,
                orphan_unwinds = unwinds,
                "pair_basis_portfolio_heartbeat"
            );
        }
        tokio::time::sleep(Duration::from_millis(opts.poll_ms)).await;
    };

    // Mandatory fail-closed shutdown verification across EVERY slot.
    let mut unverified_errs = Vec::new();
    let mut slot_reports = Vec::with_capacity(coords.len());
    for c in &mut coords {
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
    let sig_handle = shutdown.install_signal_handlers()?;
    let res = run_guarded_portfolio_loop(
        &cfg.portfolio_id,
        cfg.portfolio_max_notional_usd,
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
