//! Shared portfolio equity accounting, single-batch multi-symbol venue refresh, and
//! deterministic cross-symbol action prioritization for `Arcus <-> TradeXYZ` portfolio mode.

use super::append_path_suffix;
use super::budget::PendingMarkoutRecord;
use super::corporate_actions::CorporateActionTracker;
use super::portfolio_config::ArcusXyzPortfolioConfig;
use super::preflight::LiveHandles;
use super::risk::{MtmStopStore, PersistentHaltGate};
use super::venues::{BudgetVenue, ShmBookFeed, VenueSnapshot, tag_venue_err};
use crate::daily_loss::DailyLossGuard;
use crate::exchanges::arcus::{
    self, Market as ArcusMarket, Position as ArcusPosition, Side as ArcusSide,
};
use crate::exchanges::hyperliquid::{
    AccountState as HlAccountState, PerpMarket, aggregate_multi_dex_equity,
    aggregate_multi_dex_margin_used,
};
use crate::execution::{CancelLeaseSupervisor, PreTradeRiskPipeline};
use crate::order_budget::MultiBucketOrderBudget;
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusLegPnlTracker, ArcusXyzBasisConfig, ArcusXyzBasisEngine, BasisAction,
    VerifiedLegTerminal, parse_hl_market_liquidation_px, parse_hl_market_position,
};
use crate::telemetry_sink::{StrategySnapshot, TelemetrySink};
use aleph_domain::Clock;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;

pub(super) struct PortfolioSlot {
    pub(super) cfg: ArcusXyzBasisConfig,
    pub(super) arc_market: ArcusMarket,
    pub(super) hl_market: PerpMarket,
    pub(super) shm_feed: Option<ShmBookFeed>,
    pub(super) engine: ArcusXyzBasisEngine,
    pub(super) corp_tracker: CorporateActionTracker,
    pub(super) last_arc_snap: Option<ArcusBookSnapshot>,
    pub(super) pending_markouts: VecDeque<PendingMarkoutRecord>,
}

pub(super) fn slot_shutdown_ids(slots: &[PortfolioSlot]) -> Vec<(u16, String, u32)> {
    slots
        .iter()
        .map(|s| {
            (
                s.arc_market.market_id,
                s.cfg.hl_coin.clone(),
                s.hl_market.asset_id,
            )
        })
        .collect()
}

pub(super) struct SharedPortfolioState {
    pub(super) basis: PortfolioEquityBasis,
    pub(super) daily_loss: DailyLossGuard,
    pub(super) halt_gate: PersistentHaltGate,
    pub(super) mtm_store: MtmStopStore,
    pub(super) dms_supervisor: CancelLeaseSupervisor,
    pub(super) order_budget: MultiBucketOrderBudget,
    pub(super) risk_pipeline: PreTradeRiskPipeline,
    pub(super) session_eq: f64,
    pub(super) consecutive_poll_errors: u32,
    pub(super) consecutive_lease_errors: u32,
    pub(super) last_lease_recovery_mono_ns: Option<u64>,
    pub(super) consecutive_residual_rejects: u32,
    pub(super) arcus_order_rate_limited: bool,
    pub(super) hl_order_rate_limited: bool,
    pub(super) process_started_mono_ns: u64,
}

/// Exchange-verified Arcus close fill produced by `--portfolio-flatten-once`.
pub(crate) struct VerifiedArcusCloseFill {
    pub(crate) side: ArcusSide,
    pub(crate) proof: VerifiedLegTerminal,
    pub(crate) quote_asset: String,
}

/// Separation between verified execution-fill reconciliation and out-of-band flat resyncs.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct FlatRecoveryOutcome {
    pub(crate) verified_fill_markets: Vec<u16>,
    pub(crate) resynced_flat_markets: Vec<u16>,
}

/// Portfolio-wide equity checkpoint combining one Hyperliquid multi-DEX equity baseline with
/// per-market Arcus PnL trackers across all active symbol slots.
#[derive(Serialize, Deserialize)]
pub(crate) struct PortfolioEquityBasis {
    pub(super) scope: String,
    pub(super) allocated: f64,
    pub(super) limit_pct: f64,
    #[serde(with = "rust_decimal::serde::str")]
    pub(crate) initial_hl_equity: Decimal,
    pub(crate) arc_trackers: BTreeMap<u16, ArcusLegPnlTracker>,
}

impl PortfolioEquityBasis {
    pub(crate) fn path(cfg: &ArcusXyzPortfolioConfig) -> PathBuf {
        append_path_suffix(&cfg.base.daily_loss_state_path, ".portfolio_basis")
    }

    pub(crate) fn scope_for(cfg: &ArcusXyzPortfolioConfig, scopes: &[String; 2]) -> String {
        format!(
            "{}/{}/{}/{}",
            scopes[0],
            scopes[1],
            cfg.base.hl_dex,
            cfg.sorted_scope_key()
        )
    }

    /// Reconcile stale non-zero Arcus trackers after an authoritative flat verification
    /// (`--portfolio-flatten-once --reconcile-journal`), applying ONLY exchange-verified close
    /// fills via [`ArcusLegPnlTracker::record_verified_fill`] and strictly calling
    /// `sync_position(0, None)` (without fabricating synthetic realized PnL or fees from live BBO)
    /// for markets already flat on venue.
    pub(crate) fn reconcile_flat_on_recovery(
        cfg: &ArcusXyzPortfolioConfig,
        scopes: &[String; 2],
        verified_fills: &BTreeMap<u16, VerifiedArcusCloseFill>,
    ) -> Result<FlatRecoveryOutcome> {
        let bytes = match fs::read(Self::path(cfg)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(FlatRecoveryOutcome::default());
            }
            Err(e) => return Err(e.into()),
        };
        let mut state: Self = serde_json::from_slice(&bytes)?;
        let expected_scope = Self::scope_for(cfg, scopes);
        ensure!(
            state.scope == expected_scope
                && state.allocated == cfg.base.allocated_capital_usd
                && state.limit_pct == cfg.base.daily_loss_limit_pct,
            "portfolio equity checkpoint scope/allocation mismatch during flat recovery"
        );
        let mut outcome = FlatRecoveryOutcome::default();
        for (&mid, tracker) in &mut state.arc_trackers {
            if tracker.position().is_zero() {
                continue;
            }
            if let Some(fill) = verified_fills.get(&mid)
                && fill.proof.filled_qty > Decimal::ZERO
            {
                tracker.record_verified_fill(fill.side, &fill.proof, &fill.quote_asset)?;
                if tracker.position().is_zero() {
                    outcome.verified_fill_markets.push(mid);
                    continue;
                }
            }
            tracker.sync_position(Decimal::ZERO, None);
            outcome.resynced_flat_markets.push(mid);
        }
        if !outcome.verified_fill_markets.is_empty() || !outcome.resynced_flat_markets.is_empty() {
            state.persist(cfg)?;
        }
        Ok(outcome)
    }

    pub(crate) fn read(
        cfg: &ArcusXyzPortfolioConfig,
        scopes: &[String; 2],
        hl: Decimal,
        market_ids: &[u16],
    ) -> Result<(Self, bool)> {
        let scope = Self::scope_for(cfg, scopes);
        match fs::read(Self::path(cfg)) {
            Ok(bytes) => {
                let mut state: Self = serde_json::from_slice(&bytes)?;
                ensure!(
                    state.scope == scope
                        && state.allocated == cfg.base.allocated_capital_usd
                        && state.limit_pct == cfg.base.daily_loss_limit_pct
                        && state.arc_trackers.values().all(|t| t.position().is_zero()),
                    "portfolio equity checkpoint does not match flat startup scope and allocation"
                );
                ensure!(
                    cfg.base.daily_loss_state_path.try_exists()?,
                    "portfolio equity checkpoint missing its daily loss state"
                );
                for &mid in market_ids {
                    state
                        .arc_trackers
                        .entry(mid)
                        .or_insert_with(|| ArcusLegPnlTracker::new(Decimal::ZERO, None));
                }
                Ok((state, false))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ensure!(
                    !cfg.base.daily_loss_state_path.try_exists()?,
                    "existing guard lacks an attributable portfolio equity checkpoint; reconcile before restart"
                );
                let mut arc_trackers = BTreeMap::new();
                for &mid in market_ids {
                    arc_trackers.insert(mid, ArcusLegPnlTracker::new(Decimal::ZERO, None));
                }
                Ok((
                    Self {
                        scope,
                        allocated: cfg.base.allocated_capital_usd,
                        limit_pct: cfg.base.daily_loss_limit_pct,
                        initial_hl_equity: hl,
                        arc_trackers,
                    },
                    true,
                ))
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn tracker_clone(&self, market_id: u16) -> ArcusLegPnlTracker {
        self.arc_trackers
            .get(&market_id)
            .cloned()
            .unwrap_or_else(|| ArcusLegPnlTracker::new(Decimal::ZERO, None))
    }

    pub(crate) fn update_tracker(&mut self, market_id: u16, tracker: ArcusLegPnlTracker) {
        self.arc_trackers.insert(market_id, tracker);
    }

    /// Sum estimated Arcus PnL (USD) across all markets EXCEPT `exclude_market_id`.
    pub(crate) fn other_arc_pnl_usd(
        &self,
        exclude_market_id: u16,
        mids: &BTreeMap<u16, Decimal>,
    ) -> Result<f64> {
        let mut sum = 0.0;
        for (&mid_id, tracker) in &self.arc_trackers {
            if mid_id == exclude_market_id {
                continue;
            }
            let mark = mids.get(&mid_id).and_then(|d| d.to_f64()).unwrap_or(0.0);
            let pnl = if tracker.position().is_zero() {
                tracker.realized_pnl_usd() - tracker.estimated_fees_usd()
            } else {
                tracker
                    .estimated_total_pnl_usd(mark)
                    .with_context(|| format!("Arcus cost basis unavailable for market {mid_id}"))?
            };
            sum += pnl;
        }
        ensure!(sum.is_finite(), "non-finite sibling Arcus PnL");
        Ok(sum)
    }

    /// Total portfolio equity combining HL delta and all Arcus market trackers.
    pub(crate) fn total_equity(
        &self,
        hl: Decimal,
        mids: &BTreeMap<u16, Decimal>,
    ) -> Result<(f64, f64, f64)> {
        let hl_delta = (hl - self.initial_hl_equity)
            .to_f64()
            .context("invalid HL equity delta")?;
        let arc_total = self.other_arc_pnl_usd(u16::MAX, mids)?;
        let total = self.allocated + hl_delta + arc_total;
        ensure!(
            total.is_finite(),
            "combined portfolio valuation unavailable"
        );
        Ok((total, hl_delta, arc_total))
    }

    pub(crate) fn persist(&self, cfg: &ArcusXyzPortfolioConfig) -> Result<()> {
        crate::checkpoint::write_private_checkpoint(&Self::path(cfg), &serde_json::to_vec(self)?)
    }
}

/// One shared account & market-metadata snapshot fetched ONCE for all N portfolio symbols.
pub(crate) struct PortfolioAccountBatch {
    pub(crate) fetched_mono_ns: u64,
    pub(crate) oracle_request_ms: u64,
    pub(crate) arc_positions: BTreeMap<u16, ArcusPosition>,
    pub(crate) arc_equity: Decimal,
    pub(crate) arc_margin_used: Decimal,
    pub(crate) core_state: HlAccountState,
    pub(crate) dex_state: HlAccountState,
    pub(crate) hl_equity: Decimal,
    pub(crate) hl_margin_used: Decimal,
    pub(crate) hl_markets: HashMap<String, PerpMarket>,
}

impl PortfolioAccountBatch {
    /// Extract the per-symbol [`VenueSnapshot`] without any extra network calls.
    pub(crate) fn snapshot_for(&self, arc_market_id: u16, hl_coin: &str) -> Result<VenueSnapshot> {
        let inv_arc = self
            .arc_positions
            .get(&arc_market_id)
            .map(|p| p.size)
            .unwrap_or(Decimal::ZERO);
        let inv_xyz = parse_hl_market_position(&self.dex_state, hl_coin)?;
        let hl_liq_px = parse_hl_market_liquidation_px(&self.dex_state, hl_coin)?;
        let hl_market = self.hl_markets.get(hl_coin).cloned();
        let hl_oracle_px = hl_market.as_ref().map(|m| m.oracle_price);
        let hl_oracle_request_ms = hl_market.as_ref().map(|_| self.oracle_request_ms);
        Ok(VenueSnapshot {
            core_time: self.core_state.time,
            inv_arc,
            inv_xyz,
            hl_equity: self.hl_equity,
            arc_equity: self.arc_equity,
            arc_margin_used: self.arc_margin_used,
            hl_margin_used: self.hl_margin_used,
            hl_liq_px,
            hl_oracle_px,
            hl_oracle_request_ms,
            hl_market,
            hl_account_time_ms: self.dex_state.time,
        })
    }
}

/// Fetch positions, equities, margins, and HL DEX market metadata for ALL portfolio symbols in
/// one parallel network round (`weight 24` total regardless of symbol count).
pub(crate) async fn fetch_portfolio_account_batch<C: Clock>(
    handles: &LiveHandles,
    hl_dex: &str,
    clock: &C,
) -> Result<PortfolioAccountBatch> {
    let oracle_request_ms = clock.now_unix_ms();
    let (arc_pos_res, arc_acct_res, core_res, dex_res, markets_res) = tokio::join!(
        handles.arc_info.positions(&handles.arc_account),
        handles.arc_info.account(&handles.arc_account),
        handles.hl_info.account_state(&handles.hl_account),
        handles
            .hl_info
            .account_state_for_dex(&handles.hl_account, hl_dex),
        handles
            .hl_info
            .perpetual_markets((!hl_dex.is_empty()).then_some(hl_dex)),
    );
    let arc_positions = arc_pos_res.map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?;
    let arc_acct: arcus::AccountSummary =
        arc_acct_res.map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?;
    let arc_equity = arc_acct.equity;
    let arc_margin_used = (arc_acct.equity - arc_acct.free_collateral).max(Decimal::ZERO);
    let core_state = core_res.map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?;
    let dex_state = dex_res.map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?;
    let hl_equity = aggregate_multi_dex_equity(&core_state, &[(hl_dex, &dex_state)])?;
    let hl_margin_used = aggregate_multi_dex_margin_used(&core_state, &[(hl_dex, &dex_state)])?;
    let hl_markets = markets_res
        .map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?
        .into_iter()
        .map(|m| (m.asset.name.clone(), m))
        .collect();
    Ok(PortfolioAccountBatch {
        fetched_mono_ns: clock.now_monotonic_ns().0,
        oracle_request_ms,
        arc_positions,
        arc_equity,
        arc_margin_used,
        core_state,
        dex_state,
        hl_equity,
        hl_margin_used,
        hl_markets,
    })
}

/// Conservative open notional (USD) when a slot misses SHM/REST books on a tick.
#[must_use]
pub(crate) fn fallback_open_notional_usd(
    slot_pos: Decimal,
    last_arc: Option<&ArcusBookSnapshot>,
    hl_oracle: Option<Decimal>,
    max_notional_usd: f64,
) -> f64 {
    if slot_pos <= Decimal::ZERO {
        return 0.0;
    }
    let mark = last_arc
        .map(|b| (b.bid_px + b.ask_px) / Decimal::TWO)
        .filter(|px| *px > Decimal::ZERO)
        .or_else(|| hl_oracle.filter(|px| *px > Decimal::ZERO));
    mark.and_then(|px| (slot_pos * px).to_f64())
        .filter(|u| u.is_finite() && *u > 0.0)
        .unwrap_or_else(|| max_notional_usd.max(0.0))
}

pub(crate) fn add_shm_miss_open(
    s: &PortfolioSlot,
    snap: &VenueSnapshot,
    open: &mut usize,
    usd: &mut f64,
) {
    let pos = snap.inv_arc.abs().max(snap.inv_xyz.abs());
    if !pos.is_zero() {
        *open += 1;
        *usd += fallback_open_notional_usd(
            pos,
            s.last_arc_snap.as_ref(),
            snap.hl_oracle_px,
            s.cfg.max_notional_usd,
        );
    }
}

/// Evaluated action candidate for one slot in the portfolio loop.
#[derive(Clone, Copy)]
pub(crate) struct PortfolioSlotEval<'a> {
    pub(crate) slot_idx: usize,
    pub(crate) action: &'a BasisAction,
    pub(crate) clip_usd: f64,
}

/// Release `in_flight` on every slot whose action was not selected for dispatch.
pub(crate) fn release_unchosen_in_flight(slots: &mut [PortfolioSlot], chosen_idx: Option<usize>) {
    for (idx, slot) in slots.iter_mut().enumerate() {
        if chosen_idx != Some(idx) && slot.engine.in_flight() {
            slot.engine.clear_undispatched_in_flight();
        }
    }
}

/// Select at most one slot for dispatch and release `in_flight` on all other slots.
pub(crate) fn choose_and_release_portfolio_slot(
    slots: &mut [PortfolioSlot],
    slot_actions: &[Option<BasisAction>],
    current_portfolio_notional_usd: f64,
    portfolio_max_notional_usd: f64,
) -> Option<usize> {
    let evals: Vec<PortfolioSlotEval<'_>> = slot_actions
        .iter()
        .enumerate()
        .filter_map(|(i, act)| {
            act.as_ref().map(|a| PortfolioSlotEval {
                slot_idx: i,
                action: a,
                clip_usd: slots[i].cfg.clip_usd,
            })
        })
        .collect();
    let chosen = select_best_portfolio_action(
        &evals,
        current_portfolio_notional_usd,
        portfolio_max_notional_usd,
    );
    drop(evals);
    release_unchosen_in_flight(slots, chosen);
    chosen
}

/// Deterministic cross-symbol action scheduler:
/// 1. `HaltAndFlatten` (immediate safety halt)
/// 2. `EmergencyReduceArcus` / `HedgeResidualXyz` (immediate single-leg residual repair)
/// 3. `ExitPairIoc` (lock profit & release margin first)
/// 4. `EnterPairIoc` with highest `(raw_edge_bp - req_edge_bp)` surplus that fits within
///    `portfolio_max_notional_usd`!
#[must_use]
pub(crate) fn select_best_portfolio_action(
    evals: &[PortfolioSlotEval<'_>],
    current_portfolio_notional_usd: f64,
    portfolio_max_notional_usd: f64,
) -> Option<usize> {
    if let Some(e) = evals
        .iter()
        .find(|e| matches!(e.action, BasisAction::HaltAndFlatten { .. }))
    {
        return Some(e.slot_idx);
    }
    if let Some(e) = evals.iter().find(|e| {
        matches!(
            e.action,
            BasisAction::EmergencyReduceArcus { .. } | BasisAction::HedgeResidualXyz { .. }
        )
    }) {
        return Some(e.slot_idx);
    }
    if let Some(e) = evals
        .iter()
        .find(|e| matches!(e.action, BasisAction::ExitPairIoc { .. }))
    {
        return Some(e.slot_idx);
    }
    let mut best: Option<(usize, f64)> = None;
    for e in evals {
        if let BasisAction::EnterPairIoc {
            raw_edge_bp,
            req_edge_bp,
            ..
        } = e.action
        {
            if current_portfolio_notional_usd + e.clip_usd > portfolio_max_notional_usd + 1e-6 {
                continue;
            }
            let surplus = raw_edge_bp - req_edge_bp;
            if best.is_none_or(|(_, best_surplus)| surplus > best_surplus) {
                best = Some((e.slot_idx, surplus));
            }
        }
    }
    best.map(|(idx, _)| idx)
}

/// 60-second rolling telemetry accumulator for single-process multi-symbol portfolio mode.
///
/// Captures per-symbol peak cross-venue edge, hold-reason distribution, SHM feed health, and
/// dispatch count with zero extra API weight so live operators immediately see any silent
/// gate/depth/staleness blocker.
#[derive(Debug, Default)]
pub(crate) struct PortfolioHeartbeatTracker {
    pub(crate) ticks: u64,
    pub(crate) shm_ok: u64,
    pub(crate) shm_miss: u64,
    pub(crate) dispatches: u64,
    pub(crate) best_edge_bps: f64,
    pub(crate) best_edge_sym: String,
    pub(crate) last_edges: BTreeMap<String, f64>,
    pub(crate) open_positions: BTreeMap<String, (Decimal, f64)>,
    pub(crate) hold_reasons: BTreeMap<&'static str, u64>,
}

/// Snapshot produced once per 60s heartbeat window before resetting accumulators.
#[derive(Debug, Clone)]
pub(crate) struct PortfolioHeartbeatSummary {
    pub(crate) ticks: u64,
    pub(crate) shm_ok_pct: f64,
    pub(crate) dispatches: u64,
    pub(crate) best_edge_sym: String,
    pub(crate) best_edge_bps: f64,
    pub(crate) edges: String,
    pub(crate) open_pos: String,
    pub(crate) holds: String,
}

impl PortfolioHeartbeatTracker {
    pub(crate) fn record_tick(&mut self) {
        self.ticks = self.ticks.saturating_add(1);
    }

    pub(crate) fn record_shm_miss(&mut self) {
        self.shm_miss = self.shm_miss.saturating_add(1);
    }

    pub(crate) fn record_slot_eval(
        &mut self,
        symbol: &str,
        arc_bid: Decimal,
        arc_ask: Decimal,
        hl_bid: Decimal,
        hl_ask: Decimal,
        action: &BasisAction,
    ) {
        self.shm_ok = self.shm_ok.saturating_add(1);
        let mid = ((arc_bid + arc_ask) / Decimal::TWO).to_f64().unwrap_or(0.0);
        if mid.is_finite() && mid > 0.0 {
            let e_long_hl = (arc_bid - hl_ask).to_f64().unwrap_or(0.0) / mid * 10_000.0;
            let e_short_hl = (hl_bid - arc_ask).to_f64().unwrap_or(0.0) / mid * 10_000.0;
            let best_dir = e_long_hl.max(e_short_hl);
            if best_dir.is_finite() {
                let short_sym = symbol.strip_suffix("-USD").unwrap_or(symbol);
                self.last_edges.insert(short_sym.to_owned(), best_dir);
                if self.best_edge_sym.is_empty() || best_dir > self.best_edge_bps {
                    self.best_edge_bps = best_dir;
                    self.best_edge_sym = short_sym.to_owned();
                }
            }
        }
        if let BasisAction::Hold { reason } = action {
            *self.hold_reasons.entry(reason).or_insert(0) += 1;
        }
    }

    pub(crate) fn record_open_slot(
        &mut self,
        symbol: &str,
        inv_arc: Decimal,
        arc_bid: Decimal,
        arc_ask: Decimal,
        hl_bid: Decimal,
        hl_ask: Decimal,
    ) {
        let mid = ((arc_bid + arc_ask) / Decimal::TWO).to_f64().unwrap_or(0.0);
        if !mid.is_finite() || mid <= 0.0 || inv_arc.is_zero() {
            return;
        }
        let close_edge_bp = if inv_arc > Decimal::ZERO {
            (arc_bid - hl_ask).to_f64().unwrap_or(0.0) / mid * 10_000.0
        } else {
            (hl_bid - arc_ask).to_f64().unwrap_or(0.0) / mid * 10_000.0
        };
        if close_edge_bp.is_finite() {
            let short_sym = symbol.strip_suffix("-USD").unwrap_or(symbol);
            self.open_positions
                .insert(short_sym.to_owned(), (inv_arc, close_edge_bp));
        }
    }

    pub(crate) fn record_dispatch(&mut self) {
        self.dispatches = self.dispatches.saturating_add(1);
    }

    pub(crate) fn drain_summary(&mut self) -> PortfolioHeartbeatSummary {
        let total_reads = self.shm_ok.saturating_add(self.shm_miss);
        let shm_ok_pct = if total_reads == 0 {
            0.0
        } else {
            ((self.shm_ok as f64 / total_reads as f64) * 1000.0).round() / 10.0
        };
        let edges = self
            .last_edges
            .iter()
            .map(|(s, e)| format!("{s}:{e:+.1}"))
            .collect::<Vec<_>>()
            .join(",");
        let mut hold_pairs: Vec<(&'static str, u64)> =
            self.hold_reasons.iter().map(|(&k, &v)| (k, v)).collect();
        hold_pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let holds = hold_pairs
            .into_iter()
            .take(4)
            .map(|(k, v)| format!("{k}:{v}"))
            .collect::<Vec<_>>()
            .join(",");
        let open_pos = if self.open_positions.is_empty() {
            "none".into()
        } else {
            self.open_positions
                .iter()
                .map(|(s, (inv, e))| format!("{s}:{inv:+}({e:+.1}bp)"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let out = PortfolioHeartbeatSummary {
            ticks: self.ticks,
            shm_ok_pct,
            dispatches: self.dispatches,
            best_edge_sym: if self.best_edge_sym.is_empty() {
                "none".into()
            } else {
                std::mem::take(&mut self.best_edge_sym)
            },
            best_edge_bps: (self.best_edge_bps * 100.0).round() / 100.0,
            edges,
            open_pos,
            holds,
        };
        self.ticks = 0;
        self.shm_ok = 0;
        self.shm_miss = 0;
        self.dispatches = 0;
        self.best_edge_bps = 0.0;
        self.last_edges.clear();
        self.open_positions.clear();
        self.hold_reasons.clear();
        out
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_and_reset(
        &mut self,
        slots: usize,
        open_slots: usize,
        lease_ok: bool,
        arc_eq: f64,
        hl_eq: f64,
        session_eq: f64,
        notional_usd: f64,
    ) {
        let hb = self.drain_summary();
        tracing::info!(
            slots,
            open_slots,
            lease_ok,
            arc_eq = (arc_eq * 100.0).round() / 100.0,
            hl_eq = (hl_eq * 100.0).round() / 100.0,
            session_eq = (session_eq * 100.0).round() / 100.0,
            notional_usd = (notional_usd * 100.0).round() / 100.0,
            ticks = hb.ticks,
            shm_ok_pct = hb.shm_ok_pct,
            dispatches = hb.dispatches,
            best_edge_sym = %hb.best_edge_sym,
            best_edge_bps = hb.best_edge_bps,
            open_pos = %hb.open_pos,
            edges = %hb.edges,
            holds = %hb.holds,
            "portfolio_heartbeat"
        );
    }
}

/// Build a periodic [`StrategySnapshot`] for Oasis monitor ingestion and staleness liveness.
///
/// Matches single-symbol `emit_basis_snapshot` semantics: when flat or holding heterogeneous
/// multi-symbol positions, `exchange_position` and `mid` remain `0.0` (avoiding nonsensical
/// share-count sums across tickers) while `confirmed_position` sums net cross-venue residuals.
pub(crate) fn build_portfolio_snapshot(
    shared: &SharedPortfolioState,
    session_start_equity: f64,
    slots: &[PortfolioSlot],
    require_arcus_cancel_lease: bool,
    lease_ok: bool,
    force_halt: bool,
) -> StrategySnapshot {
    let risk_scale = shared.daily_loss.risk_scale();
    let any_blocked = slots.iter().any(|s| s.engine.residual_blocked().is_some());
    let defense_regime = if force_halt || risk_scale <= 0.0 || any_blocked {
        "halt"
    } else if risk_scale < 1.0 || (require_arcus_cancel_lease && !lease_ok) {
        "reduce_only"
    } else {
        "normal"
    };
    let open: Vec<&PortfolioSlot> = slots
        .iter()
        .filter(|s| !s.engine.inv_arc().is_zero() || !s.engine.inv_xyz().is_zero())
        .collect();
    let confirmed_position: f64 = open
        .iter()
        .map(|s| {
            (s.engine.inv_arc() + s.engine.inv_xyz())
                .to_f64()
                .unwrap_or(0.0)
        })
        .sum();
    let mut snap = StrategySnapshot {
        equity: shared.session_eq,
        session_start_equity,
        daily_loss: Some(shared.daily_loss.snapshot()),
        confirmed_position,
        defense_regime: Some(defense_regime),
        ..StrategySnapshot::default()
    };
    if let [s] = open.as_slice() {
        snap.exchange_position = s.engine.inv_arc().to_f64().unwrap_or(0.0);
        if let Some(book) = s.last_arc_snap.as_ref() {
            let m = ((book.bid_px + book.ask_px) * Decimal::new(5, 1))
                .to_f64()
                .unwrap_or(0.0);
            snap.mid = m;
            snap.spread_bps = if m > 0.0 {
                (book.ask_px - book.bid_px)
                    .to_f64()
                    .map_or(0.0, |d| d / m * 10_000.0)
            } else {
                0.0
            };
            snap.mark_source = Some("local_book");
            snap.mark_sampled_ms = Some(book.receipt_ms);
            snap.mark_feed_ms = Some(book.source_ms);
        }
    }
    snap
}

#[allow(clippy::too_many_arguments)]
pub(super) fn maybe_emit_portfolio_snapshot(
    telemetry: Option<&TelemetrySink>,
    last_snapshot_mono_ns: &mut Option<u64>,
    now_mono_ns: u64,
    shared: &SharedPortfolioState,
    session_start_equity: f64,
    slots: &[PortfolioSlot],
    require_arcus_cancel_lease: bool,
    lease_ok: bool,
) {
    if last_snapshot_mono_ns.is_some_and(|prev| now_mono_ns.saturating_sub(prev) < 5_000_000_000) {
        return;
    }
    *last_snapshot_mono_ns = Some(now_mono_ns);
    if let Some(sink) = telemetry {
        sink.snapshot(build_portfolio_snapshot(
            shared,
            session_start_equity,
            slots,
            require_arcus_cancel_lease,
            lease_ok,
            false,
        ));
    }
}
