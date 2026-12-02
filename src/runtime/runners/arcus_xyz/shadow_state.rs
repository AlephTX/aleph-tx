use super::risk::{HardCapPolicy, update_dynamic_equity_cap};
use super::{
    append_path_suffix, read_env, resolve_hl_trading_account, shadow_daily_loss_state_path,
};
use crate::daily_loss::{DailyLossGuard, utc_day_now};
use crate::exchanges::arcus::{Account as ArcusAccount, Market as ArcusMarket};
use crate::exchanges::hyperliquid::{self, PerpAsset};
use crate::runtime::app_harness::ProcessLockGuard;
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusLegPnlTracker, ArcusXyzBasisConfig, ArcusXyzBasisEngine, BasisAction,
    BasisExecutionMode, ImplementationShortfallInput, ImplementationShortfallRecord,
    SequentialLeg2Decision, VenueOrderConstraints, plan_sequential_leg2,
};
use crate::strategy::oneleg::BasisVenue;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::HashMap;
use std::env;
use std::path::Path;

pub(crate) struct ShadowRunnerState {
    pub(crate) cfg: ArcusXyzBasisConfig,
    _guard_lock: ProcessLockGuard,
    pub(crate) engine: ArcusXyzBasisEngine,
    pub(crate) daily_loss: DailyLossGuard,
    arc_pnl: ArcusLegPnlTracker,
    hl_pnl: ArcusLegPnlTracker,
    pub(crate) sim_inv_arc: Decimal,
    pub(crate) sim_inv_xyz: Decimal,
    pub(crate) last_reconcile_ms: u64,
    pub(crate) simulated_fills: u64,
    pub(crate) reconcile_drifts: u64,
    pub(crate) last_is_record: Option<ImplementationShortfallRecord>,
}

#[derive(Debug, Clone)]
pub(crate) struct ShadowLiveDrift {
    pub(crate) sim_arc: Decimal,
    pub(crate) live_arc: Decimal,
    pub(crate) sim_hl: Decimal,
    pub(crate) live_hl: Decimal,
}

/// Read-only venue account identifiers resolved for periodic shadow reconciliation.
#[derive(Debug, Clone)]
pub(crate) struct ShadowReadOnlyAccounts {
    pub(crate) arc_account: ArcusAccount,
    pub(crate) hl_account: String,
}

#[derive(Debug, Clone)]
pub(crate) enum ShadowLivePollOutcome {
    NotDue,
    Unconfigured,
    ReconciledOk { live_arc: Decimal, live_hl: Decimal },
    DriftDetected(ShadowLiveDrift),
    Offline { error: String },
}

pub(crate) fn resolve_shadow_readonly_accounts(
    env_path: Option<&Path>,
) -> Result<Option<ShadowReadOnlyAccounts>> {
    let file_map = match env_path {
        Some(p) => read_env(p)?,
        None => HashMap::new(),
    };
    let lookup = |key: &str| -> Option<String> {
        file_map
            .get(key)
            .cloned()
            .or_else(|| env::var(key).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let (Some(arc_addr), Some(hl_master)) = (
        lookup("ARCUS_ACCOUNT_ADDRESS"),
        lookup("HYPERLIQUID_ACCOUNT_ADDRESS"),
    ) else {
        return Ok(None);
    };
    let arc_idx: u8 = lookup("ARCUS_ACCOUNT_INDEX")
        .as_deref()
        .unwrap_or("0")
        .parse()
        .context("invalid ARCUS_ACCOUNT_INDEX")?;
    let vault = lookup("HYPERLIQUID_VAULT_ADDRESS");
    let (_, hl_account) = resolve_hl_trading_account(&hl_master, vault.as_deref());
    let arc_account = ArcusAccount::new(&arc_addr, arc_idx)?;
    Ok(Some(ShadowReadOnlyAccounts {
        arc_account,
        hl_account,
    }))
}

impl ShadowRunnerState {
    pub(crate) fn open_with_constraints(
        cfg: ArcusXyzBasisConfig,
        constraints: VenueOrderConstraints,
    ) -> Result<Self> {
        if let Some(ref cap_path) = cfg.hard_cap_file_path {
            let cap = HardCapPolicy::load_readonly(cap_path)?;
            ensure!(
                cfg.canary_max_order_usd <= cap.max_order_usd
                    && cfg.canary_max_total_notional_usd <= cap.max_total_notional_usd,
                "shadow profile exceeds read-only 0444 hard cap"
            );
        }
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone())?;
        engine.set_constraints(constraints);
        let _ = update_dynamic_equity_cap(
            &mut engine,
            &cfg,
            cfg.allocated_capital_usd * 0.5,
            cfg.allocated_capital_usd * 0.5,
        );
        let shadow_daily_loss_path = shadow_daily_loss_state_path(&cfg.daily_loss_state_path);
        let shadow_lock_path = append_path_suffix(&shadow_daily_loss_path, ".lock");
        let _guard_lock = ProcessLockGuard::acquire(&shadow_lock_path)?;
        let daily_loss = DailyLossGuard::open(
            Some(shadow_daily_loss_path),
            cfg.daily_loss_limit_pct,
            cfg.allocated_capital_usd,
            utc_day_now(),
        )?;
        Ok(Self {
            cfg,
            _guard_lock,
            engine,
            daily_loss,
            arc_pnl: ArcusLegPnlTracker::new(Decimal::ZERO, None),
            hl_pnl: ArcusLegPnlTracker::new(Decimal::ZERO, None),
            sim_inv_arc: Decimal::ZERO,
            sim_inv_xyz: Decimal::ZERO,
            last_reconcile_ms: 0,
            simulated_fills: 0,
            reconcile_drifts: 0,
            last_is_record: None,
        })
    }

    pub(crate) fn open(
        cfg: ArcusXyzBasisConfig,
        arc_market: &ArcusMarket,
        hl_asset: &PerpAsset,
    ) -> Result<Self> {
        let constraints = VenueOrderConstraints::from_markets(arc_market, hl_asset)?;
        Self::open_with_constraints(cfg, constraints)
    }

    pub(crate) fn shadow_equity_usd(&self, arc_mid: Decimal, hl_mid: Decimal) -> Result<f64> {
        let a = self
            .arc_pnl
            .estimated_total_pnl_usd(arc_mid.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0);
        let h = self
            .hl_pnl
            .estimated_total_pnl_usd(hl_mid.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0);
        Ok(self.cfg.allocated_capital_usd + a + h)
    }

    fn apply_sim_fill(
        &mut self,
        venue: BasisVenue,
        is_buy: bool,
        qty: Decimal,
        px: Decimal,
        fee_rate: f64,
    ) {
        if qty <= Decimal::ZERO {
            return;
        }
        let delta = if is_buy { qty } else { -qty };
        match venue {
            BasisVenue::Arcus => {
                self.sim_inv_arc += delta;
                self.arc_pnl.record_fill(is_buy, qty, px, fee_rate);
            }
            BasisVenue::Hyperliquid => {
                self.sim_inv_xyz += delta;
                self.hl_pnl.record_fill(is_buy, qty, px, fee_rate);
            }
        }
    }

    pub(crate) fn step(
        &mut self,
        eval_now_ms: u64,
        arc_rx_ms: u64,
        hl_rx_ms: u64,
        arc_snap: &ArcusBookSnapshot,
        hl_book: &hyperliquid::ValidatedBook,
        lease_verified: bool,
    ) -> Result<BasisAction> {
        let effective_lease_ok = !self.cfg.require_arcus_cancel_lease || lease_verified;
        let action = self.engine.on_books(
            eval_now_ms,
            arc_snap,
            hl_book,
            hl_rx_ms,
            &self.daily_loss,
            effective_lease_ok,
        );
        let arc_mid = (arc_snap.bid_px + arc_snap.ask_px) / Decimal::TWO;
        let hl_mid = (hl_book.bbo.bid + hl_book.bbo.ask) / Decimal::TWO;

        match action.clone() {
            BasisAction::Hold { .. } => {}
            BasisAction::EnterPairIoc {
                direction_arcus_buy,
                qty,
                arcus_limit_px,
                xyz_limit_px,
                ..
            }
            | BasisAction::ExitPairIoc {
                direction_arcus_buy,
                qty,
                arcus_limit_px,
                xyz_limit_px,
                ..
            } => {
                let is_exit = matches!(action, BasisAction::ExitPairIoc { .. });
                self.step_pair_action(&ShadowPairStep {
                    eval_now_ms,
                    arc_snap,
                    hl_book,
                    arc_mid,
                    hl_mid,
                    direction_arcus_buy,
                    qty,
                    arcus_limit_px,
                    xyz_limit_px,
                    is_exit,
                })?;
                self.engine.reconcile_positions(
                    self.sim_inv_arc,
                    self.sim_inv_xyz,
                    arc_rx_ms,
                    hl_rx_ms,
                    eval_now_ms,
                );
            }
            BasisAction::HedgeResidualXyz {
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                let sim_qty = qty.min(if is_buy {
                    hl_book.bbo.ask_size
                } else {
                    hl_book.bbo.bid_size
                });
                if sim_qty > Decimal::ZERO {
                    self.apply_sim_fill(
                        BasisVenue::Hyperliquid,
                        is_buy,
                        sim_qty,
                        limit_price,
                        self.cfg.hl_fee_rate(true),
                    );
                    self.simulated_fills = self.simulated_fills.saturating_add(1);
                }
                self.engine.reconcile_positions(
                    self.sim_inv_arc,
                    self.sim_inv_xyz,
                    arc_rx_ms,
                    hl_rx_ms,
                    eval_now_ms,
                );
            }
            BasisAction::EmergencyReduceArcus {
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                let sim_qty = qty.min(if is_buy {
                    arc_snap.ask_sz
                } else {
                    arc_snap.bid_sz
                });
                if sim_qty > Decimal::ZERO {
                    self.apply_sim_fill(
                        BasisVenue::Arcus,
                        is_buy,
                        sim_qty,
                        limit_price,
                        self.cfg.arcus_fee_rate(true),
                    );
                    self.simulated_fills = self.simulated_fills.saturating_add(1);
                }
                self.engine.reconcile_positions(
                    self.sim_inv_arc,
                    self.sim_inv_xyz,
                    arc_rx_ms,
                    hl_rx_ms,
                    eval_now_ms,
                );
            }
            BasisAction::HaltAndFlatten { .. } => {
                if self.sim_inv_arc != Decimal::ZERO {
                    let is_buy = self.sim_inv_arc < Decimal::ZERO;
                    let q = self.sim_inv_arc.abs();
                    self.apply_sim_fill(
                        BasisVenue::Arcus,
                        is_buy,
                        q,
                        arc_mid,
                        self.cfg.arcus_fee_rate(true),
                    );
                    self.sim_inv_arc = Decimal::ZERO;
                }
                if self.sim_inv_xyz != Decimal::ZERO {
                    let is_buy = self.sim_inv_xyz < Decimal::ZERO;
                    let q = self.sim_inv_xyz.abs();
                    self.apply_sim_fill(
                        BasisVenue::Hyperliquid,
                        is_buy,
                        q,
                        hl_mid,
                        self.cfg.hl_fee_rate(true),
                    );
                    self.sim_inv_xyz = Decimal::ZERO;
                }
                let eq = self.shadow_equity_usd(arc_mid, hl_mid)?;
                self.engine.update_mtm_equity(eq);
                let _ = self.daily_loss.check(eq, utc_day_now());
                self.engine.reconcile_positions(
                    Decimal::ZERO,
                    Decimal::ZERO,
                    arc_rx_ms,
                    hl_rx_ms,
                    eval_now_ms,
                );
            }
        }
        Ok(action)
    }

    fn step_pair_action(&mut self, p: &ShadowPairStep<'_>) -> Result<()> {
        let arc_avail = if p.direction_arcus_buy {
            p.arc_snap.ask_sz
        } else {
            p.arc_snap.bid_sz
        };
        let hl_avail = if p.direction_arcus_buy {
            p.hl_book.bbo.bid_size
        } else {
            p.hl_book.bbo.ask_size
        };
        let arc_px = if p.direction_arcus_buy {
            p.arc_snap.ask_px.min(p.arcus_limit_px)
        } else {
            p.arc_snap.bid_px.max(p.arcus_limit_px)
        };
        let hl_px = if !p.direction_arcus_buy {
            p.hl_book.bbo.ask.min(p.xyz_limit_px)
        } else {
            p.hl_book.bbo.bid.max(p.xyz_limit_px)
        };
        let leg_plan = self.engine.select_leg_plan(p.direction_arcus_buy);
        match self.cfg.execution_mode {
            BasisExecutionMode::Concurrent => {
                let sim_qty = p.qty.min(arc_avail).min(hl_avail);
                if sim_qty > Decimal::ZERO {
                    self.apply_sim_fill(
                        BasisVenue::Arcus,
                        p.direction_arcus_buy,
                        sim_qty,
                        arc_px,
                        self.cfg.arcus_fee_rate(p.is_exit),
                    );
                    self.apply_sim_fill(
                        BasisVenue::Hyperliquid,
                        !p.direction_arcus_buy,
                        sim_qty,
                        hl_px,
                        self.cfg.hl_fee_rate(p.is_exit),
                    );
                    self.simulated_fills = self.simulated_fills.saturating_add(1);
                    let eq = self.shadow_equity_usd(p.arc_mid, p.hl_mid)?;
                    self.engine.update_mtm_equity(eq);
                    let _ = self.daily_loss.check(eq, utc_day_now());
                }
                let (leg1_sig, leg2_sig, l1_fee, l2_fee) = match leg_plan.first_leg {
                    BasisVenue::Arcus => (
                        arc_px,
                        hl_px,
                        self.cfg.arcus_fee_rate(p.is_exit),
                        self.cfg.hl_fee_rate(p.is_exit),
                    ),
                    BasisVenue::Hyperliquid => (
                        hl_px,
                        arc_px,
                        self.cfg.hl_fee_rate(p.is_exit),
                        self.cfg.arcus_fee_rate(p.is_exit),
                    ),
                };
                self.last_is_record = Some(ImplementationShortfallRecord::compute(
                    &ImplementationShortfallInput {
                        intent_id: format!("shadow-pair-{}", p.eval_now_ms),
                        execution_mode: self.cfg.execution_mode,
                        direction_arcus_buy: p.direction_arcus_buy,
                        leg1_venue: leg_plan.first_leg,
                        leg2_venue: leg_plan.hedge_leg,
                        leg1_is_buy: leg_plan.first_leg_is_buy,
                        target_qty: p.qty,
                        leg1_signal_px: leg1_sig,
                        leg2_signal_px: leg2_sig,
                        leg1_arrival_px: leg1_sig,
                        leg2_arrival_px: leg2_sig,
                        leg1_filled_qty: sim_qty,
                        leg1_fill_px: (sim_qty > Decimal::ZERO).then_some(leg1_sig),
                        leg2_filled_qty: sim_qty,
                        leg2_fill_px: (sim_qty > Decimal::ZERO).then_some(leg2_sig),
                        orphan_unwind_qty: Decimal::ZERO,
                        orphan_unwind_px: None,
                        leg1_fee_rate: l1_fee,
                        leg2_fee_rate: l2_fee,
                        orphan_unwind_fee_rate: l1_fee,
                        funding_net_usd: 0.0,
                        signal_ts_ms: p.eval_now_ms,
                        arrival_ts_ms: p.eval_now_ms,
                        recorded_ms: p.eval_now_ms,
                    },
                ));
            }
            BasisExecutionMode::SequentialBounded => {
                let (l1_avail, l1_px, l2_avail, l2_px, l1_fee, l2_fee) = match leg_plan.first_leg {
                    BasisVenue::Arcus => (
                        arc_avail,
                        arc_px,
                        hl_avail,
                        hl_px,
                        self.cfg.arcus_fee_rate(p.is_exit),
                        self.cfg.hl_fee_rate(p.is_exit),
                    ),
                    BasisVenue::Hyperliquid => (
                        hl_avail,
                        hl_px,
                        arc_avail,
                        arc_px,
                        self.cfg.hl_fee_rate(p.is_exit),
                        self.cfg.arcus_fee_rate(p.is_exit),
                    ),
                };
                let q1 = p.qty.min(l1_avail);
                let mut q2 = Decimal::ZERO;
                let mut q_unwind = Decimal::ZERO;
                let mut unwind_px = None;
                if q1 > Decimal::ZERO {
                    self.apply_sim_fill(
                        leg_plan.first_leg,
                        leg_plan.first_leg_is_buy,
                        q1,
                        l1_px,
                        l1_fee,
                    );
                    match plan_sequential_leg2(
                        &self.cfg, &leg_plan, q1, l1_px, p.arc_snap, p.hl_book, 0,
                    ) {
                        SequentialLeg2Decision::SkipHedgeZeroFirstFill => {}
                        SequentialLeg2Decision::DispatchBoundedHedge {
                            hedge_venue,
                            hedge_is_buy,
                            qty: leg2_target,
                            ..
                        } => {
                            q2 = leg2_target.min(l2_avail);
                            self.apply_sim_fill(hedge_venue, hedge_is_buy, q2, l2_px, l2_fee);
                        }
                        SequentialLeg2Decision::AbortAndFlattenLeg1 {
                            flatten_venue,
                            flatten_is_buy,
                            qty: flat_qty,
                            flatten_limit_px,
                            ..
                        } => {
                            q_unwind = flat_qty;
                            unwind_px = Some(flatten_limit_px);
                            self.apply_sim_fill(
                                flatten_venue,
                                flatten_is_buy,
                                q_unwind,
                                flatten_limit_px,
                                l1_fee,
                            );
                        }
                    }
                    self.simulated_fills = self.simulated_fills.saturating_add(1);
                    let eq = self.shadow_equity_usd(p.arc_mid, p.hl_mid)?;
                    self.engine.update_mtm_equity(eq);
                    let _ = self.daily_loss.check(eq, utc_day_now());
                }
                self.last_is_record = Some(ImplementationShortfallRecord::compute(
                    &ImplementationShortfallInput {
                        intent_id: format!("shadow-seq-{}", p.eval_now_ms),
                        execution_mode: self.cfg.execution_mode,
                        direction_arcus_buy: p.direction_arcus_buy,
                        leg1_venue: leg_plan.first_leg,
                        leg2_venue: leg_plan.hedge_leg,
                        leg1_is_buy: leg_plan.first_leg_is_buy,
                        target_qty: p.qty,
                        leg1_signal_px: l1_px,
                        leg2_signal_px: l2_px,
                        leg1_arrival_px: l1_px,
                        leg2_arrival_px: l2_px,
                        leg1_filled_qty: q1,
                        leg1_fill_px: (q1 > Decimal::ZERO).then_some(l1_px),
                        leg2_filled_qty: q2,
                        leg2_fill_px: (q2 > Decimal::ZERO).then_some(l2_px),
                        orphan_unwind_qty: q_unwind,
                        orphan_unwind_px: unwind_px,
                        leg1_fee_rate: l1_fee,
                        leg2_fee_rate: l2_fee,
                        orphan_unwind_fee_rate: l1_fee,
                        funding_net_usd: 0.0,
                        signal_ts_ms: p.eval_now_ms,
                        arrival_ts_ms: p.eval_now_ms,
                        recorded_ms: p.eval_now_ms,
                    },
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn reconcile_live_positions_readonly(
        &mut self,
        now_ms: u64,
        live_arc_pos: Decimal,
        live_hl_pos: Decimal,
    ) -> Option<ShadowLiveDrift> {
        if now_ms.saturating_sub(self.last_reconcile_ms) < self.cfg.account_refresh_interval_ms {
            return None;
        }
        self.last_reconcile_ms = now_ms;
        let dust = Decimal::new(1, 6);
        if (self.sim_inv_arc - live_arc_pos).abs() > dust
            || (self.sim_inv_xyz - live_hl_pos).abs() > dust
        {
            self.reconcile_drifts = self.reconcile_drifts.saturating_add(1);
            return Some(ShadowLiveDrift {
                sim_arc: self.sim_inv_arc,
                live_arc: live_arc_pos,
                sim_hl: self.sim_inv_xyz,
                live_hl: live_hl_pos,
            });
        }
        None
    }
}

struct ShadowPairStep<'a> {
    eval_now_ms: u64,
    arc_snap: &'a ArcusBookSnapshot,
    hl_book: &'a hyperliquid::ValidatedBook,
    arc_mid: Decimal,
    hl_mid: Decimal,
    direction_arcus_buy: bool,
    qty: Decimal,
    arcus_limit_px: Decimal,
    xyz_limit_px: Decimal,
    is_exit: bool,
}

pub(crate) fn reconcile_shadow_positions_from_readings(
    shadow: &mut ShadowRunnerState,
    now_ms: u64,
    reading: Option<std::result::Result<(Decimal, Decimal), String>>,
) -> ShadowLivePollOutcome {
    if now_ms.saturating_sub(shadow.last_reconcile_ms) < shadow.cfg.account_refresh_interval_ms {
        return ShadowLivePollOutcome::NotDue;
    }
    match reading {
        None => {
            shadow.last_reconcile_ms = now_ms;
            ShadowLivePollOutcome::Unconfigured
        }
        Some(Err(error)) => {
            shadow.last_reconcile_ms = now_ms;
            ShadowLivePollOutcome::Offline { error }
        }
        Some(Ok((live_arc, live_hl))) => {
            if let Some(drift) = shadow.reconcile_live_positions_readonly(now_ms, live_arc, live_hl)
            {
                ShadowLivePollOutcome::DriftDetected(drift)
            } else {
                ShadowLivePollOutcome::ReconciledOk { live_arc, live_hl }
            }
        }
    }
}
