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
use crate::exchanges::arcus::{self, Market as ArcusMarket, Position as ArcusPosition};
use crate::exchanges::hyperliquid::{
    AccountState as HlAccountState, PerpMarket, aggregate_multi_dex_equity,
    aggregate_multi_dex_margin_used,
};
use crate::execution::{CancelLeaseSupervisor, PreTradeRiskPipeline};
use crate::order_budget::MultiBucketOrderBudget;
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusLegPnlTracker, ArcusXyzBasisConfig, ArcusXyzBasisEngine, BasisAction,
    parse_hl_market_liquidation_px, parse_hl_market_position,
};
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
    pub(super) consecutive_residual_rejects: u32,
    pub(super) arcus_order_rate_limited: bool,
    pub(super) hl_order_rate_limited: bool,
    pub(super) process_started_mono_ns: u64,
}

/// Portfolio-wide equity checkpoint combining one Hyperliquid multi-DEX equity baseline with
/// per-market Arcus PnL trackers across all active symbol slots.
#[derive(Serialize, Deserialize)]
pub(crate) struct PortfolioEquityBasis {
    scope: String,
    allocated: f64,
    limit_pct: f64,
    #[serde(with = "rust_decimal::serde::str")]
    pub(crate) initial_hl_equity: Decimal,
    pub(crate) arc_trackers: BTreeMap<u16, ArcusLegPnlTracker>,
}

impl PortfolioEquityBasis {
    pub(crate) fn path(cfg: &ArcusXyzPortfolioConfig) -> PathBuf {
        append_path_suffix(&cfg.base.daily_loss_state_path, ".portfolio_basis")
    }

    pub(crate) fn read(
        cfg: &ArcusXyzPortfolioConfig,
        scopes: &[String; 2],
        hl: Decimal,
        market_ids: &[u16],
    ) -> Result<(Self, bool)> {
        let scope = format!(
            "{}/{}/{}/{}",
            scopes[0],
            scopes[1],
            cfg.base.hl_dex,
            cfg.sorted_scope_key()
        );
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

/// Evaluated action candidate for one slot in the portfolio loop.
#[derive(Clone, Copy)]
pub(crate) struct PortfolioSlotEval<'a> {
    pub(crate) slot_idx: usize,
    pub(crate) action: &'a BasisAction,
    pub(crate) clip_usd: f64,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn enter(raw: f64, req: f64) -> BasisAction {
        BasisAction::EnterPairIoc {
            direction_arcus_buy: true,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::ONE,
            xyz_limit_px: Decimal::ONE,
            raw_edge_bp: raw,
            req_edge_bp: req,
            brake_scale: 1.0,
        }
    }

    fn exit_act() -> BasisAction {
        BasisAction::ExitPairIoc {
            direction_arcus_buy: false,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::ONE,
            xyz_limit_px: Decimal::ONE,
            timed_out: false,
        }
    }

    #[test]
    fn portfolio_selector_prioritizes_exits_and_highest_surplus_entry_within_cap() {
        let a0 = enter(18.0, 16.3);
        let a1 = enter(25.0, 16.3);
        let a2 = exit_act();

        // Exit beats even a huge +25 bp entry.
        let evals = [
            PortfolioSlotEval {
                slot_idx: 0,
                action: &a0,
                clip_usd: 20.0,
            },
            PortfolioSlotEval {
                slot_idx: 1,
                action: &a1,
                clip_usd: 20.0,
            },
            PortfolioSlotEval {
                slot_idx: 2,
                action: &a2,
                clip_usd: 20.0,
            },
        ];
        assert_eq!(select_best_portfolio_action(&evals, 40.0, 60.0), Some(2));

        // Among entries, picks highest net surplus (+8.7 bp over +1.7 bp).
        let entries_only = [evals[0], evals[1]];
        assert_eq!(
            select_best_portfolio_action(&entries_only, 20.0, 60.0),
            Some(1)
        );

        // Respects shared portfolio notional ceiling (current 45 + clip 20 > 60 -> blocked).
        assert_eq!(
            select_best_portfolio_action(&entries_only, 45.0, 60.0),
            None
        );
    }

    #[test]
    fn portfolio_equity_basis_aggregates_sibling_arcus_pnl_without_drift() {
        let mut t1 = ArcusLegPnlTracker::new(Decimal::ZERO, None);
        t1.record_fill(true, Decimal::new(1, 0), Decimal::new(100, 0), 0.000225);
        let mut t2 = ArcusLegPnlTracker::new(Decimal::ZERO, None);
        t2.record_fill(true, Decimal::new(2, 0), Decimal::new(50, 0), 0.000225);
        let mut arc_trackers = BTreeMap::new();
        arc_trackers.insert(7_u16, t1);
        arc_trackers.insert(11_u16, t2);
        let basis = PortfolioEquityBasis {
            scope: "test".into(),
            allocated: 150.0,
            limit_pct: 0.033,
            initial_hl_equity: Decimal::new(50, 0),
            arc_trackers,
        };
        let mut mids = BTreeMap::new();
        mids.insert(7_u16, Decimal::new(102, 0));
        mids.insert(11_u16, Decimal::new(51, 0));

        let sib_for_7 = basis.other_arc_pnl_usd(7, &mids).unwrap();
        assert!((sib_for_7 - 1.9775).abs() < 1e-6);

        let (total, hl_delta, arc_total) =
            basis.total_equity(Decimal::new(4850, 2), &mids).unwrap();
        assert!((hl_delta + 1.5).abs() < 1e-6);
        assert!((arc_total - 3.955).abs() < 1e-6);
        assert!((total - 152.455).abs() < 1e-6);
    }
}
