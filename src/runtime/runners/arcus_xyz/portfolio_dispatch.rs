//! RAII-guarded slot execution and portfolio-wide MTM drawdown synchronization for
//! [`super::portfolio_live`].
//!
//! Ensures borrowed per-slot and shared portfolio state (`engine`, `daily_loss`, `halt_gate`,
//! `mtm_store`, `dms_supervisor`, `order_budget`, `risk_pipeline`, and rate-limit flags) is
//! ALWAYS restored on `Ok`, early `Err`, future cancellation, or panic unwind, and guarantees
//! single-symbol shutdown signals escalate into full multi-symbol [`handle_portfolio_shutdown`].

use super::budget::build_multi_bucket_order_budget;
use super::live_exec::{DispatchLoopStep, ShutdownSignalProbe, dispatch_live_action};
use super::live_gates::{
    check_adl_delta_gate, check_hl_policy_gate, check_oracle_gate, check_tail_risk_gate,
    evaluate_budget_and_risk_gates,
};
use super::live_reconcile::{LiveMutableState, LiveStaticCtx};
use super::portfolio_config::ArcusXyzPortfolioConfig;
use super::portfolio_state::{PortfolioHeartbeatTracker, PortfolioSlot, SharedPortfolioState};
use super::preflight::LiveHandles;
use super::risk::{
    EquityBasis, MtmStopStore, PersistentHaltGate, persist_mtm_stop, update_dynamic_equity_cap,
};
use super::utc_day_from_clock;
use super::venues::{ARCUS_DMS_TRACK_ID, Valuation};
use crate::daily_loss::DailyLossGuard;
use crate::execution::PreTradeRiskPipeline;
use crate::runtime::app_harness::{DmsLeaseSpec, build_dms_supervisor};
use crate::runtime::live_gateway::LiveVenueGateway;
use crate::strategy::arcus_xyz_basis::{ArcusXyzBasisEngine, BasisAction, BasisJournal};
use crate::telemetry_sink::TelemetrySink;
use aleph_domain::{SystemClock, VenueId};
use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

/// Result of evaluating and optionally dispatching one chosen portfolio slot.
pub(super) enum PortfolioSlotStep {
    Continue { positions_changed: bool },
    Shutdown { signal: String },
}

/// RAII guard restoring borrowed slot + shared portfolio state on EVERY exit path
/// (`Ok`, `?` early error, async cancellation, or panic unwind).
pub(super) struct PortfolioSlotLoan<'a> {
    slot: &'a mut PortfolioSlot,
    shared: &'a mut SharedPortfolioState,
    slot_mid_id: u16,
    dispatched: bool,
    tmp_state: Option<LiveMutableState>,
}

impl<'a> PortfolioSlotLoan<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn borrow(
        slot: &'a mut PortfolioSlot,
        shared: &'a mut SharedPortfolioState,
        p_cfg: &ArcusXyzPortfolioConfig,
        handles: &LiveHandles,
        val: &Valuation,
        fetched_mono_ns: u64,
        other_arc_pnl: f64,
        effective_dynamic_cap: f64,
        clock: &SystemClock,
    ) -> Result<Self> {
        Self::borrow_inner(
            slot,
            shared,
            p_cfg,
            handles.arc_account_index,
            Some((val.account.clone(), fetched_mono_ns)),
            other_arc_pnl,
            effective_dynamic_cap,
            clock,
        )
    }

    #[cfg(test)]
    pub(super) fn borrow_for_test(
        slot: &'a mut PortfolioSlot,
        shared: &'a mut SharedPortfolioState,
        p_cfg: &ArcusXyzPortfolioConfig,
        arc_account_index: u8,
        effective_dynamic_cap: f64,
        clock: &SystemClock,
    ) -> Result<Self> {
        Self::borrow_inner(
            slot,
            shared,
            p_cfg,
            arc_account_index,
            None,
            0.0,
            effective_dynamic_cap,
            clock,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn borrow_inner(
        slot: &'a mut PortfolioSlot,
        shared: &'a mut SharedPortfolioState,
        p_cfg: &ArcusXyzPortfolioConfig,
        arc_account_index: u8,
        cached_account: Option<(super::venues::VenueSnapshot, u64)>,
        other_arc_pnl: f64,
        effective_dynamic_cap: f64,
        clock: &SystemClock,
    ) -> Result<Self> {
        let base = &p_cfg.base;
        let slot_mid_id = slot.arc_market.market_id;
        let slot_tracker = shared.basis.tracker_clone(slot_mid_id);
        let today = utc_day_from_clock(clock);
        // Construct ALL fallible placeholders before mutating `slot` or `shared` so an error
        // here never wipes `slot.engine` or replaces an Armed DMS with an Unarmed default.
        let placeholder_engine = ArcusXyzBasisEngine::new(slot.cfg.clone())?;
        let placeholder_dl =
            DailyLossGuard::open(None, base.daily_loss_limit_pct, shared.session_eq, today)?;
        let placeholder_halt = PersistentHaltGate::open(None)?;
        let placeholder_mtm = MtmStopStore::open(base);
        let placeholder_dms = build_dms_supervisor(DmsLeaseSpec {
            track_id: ARCUS_DMS_TRACK_ID,
            venue_id: VenueId::ARCUS,
            account_index: arc_account_index,
            market_id: None,
            policy: base.dms_preset.policy(),
            max_daily_fires: base.dms_max_daily_fires,
            today_utc_day: today,
        })?;
        let placeholder_budget = build_multi_bucket_order_budget(base)?;
        let placeholder_pipeline = PreTradeRiskPipeline::new(p_cfg.portfolio_max_notional_usd)?;

        let slot_engine = std::mem::replace(&mut slot.engine, placeholder_engine);
        let slot_shm = slot.shm_feed.take();
        let slot_markouts = std::mem::take(&mut slot.pending_markouts);
        let slot_last_arc = slot.last_arc_snap.take();
        let shared_daily_loss = std::mem::replace(&mut shared.daily_loss, placeholder_dl);
        let shared_halt_gate = std::mem::replace(&mut shared.halt_gate, placeholder_halt);
        let shared_mtm = std::mem::replace(&mut shared.mtm_store, placeholder_mtm);
        let shared_dms = std::mem::replace(&mut shared.dms_supervisor, placeholder_dms);
        let shared_budget = std::mem::replace(&mut shared.order_budget, placeholder_budget);
        let shared_pipeline = std::mem::replace(&mut shared.risk_pipeline, placeholder_pipeline);
        let tmp_state = LiveMutableState {
            shm_feed: slot_shm,
            engine: slot_engine,
            basis: EquityBasis::for_portfolio_slot(
                base.allocated_capital_usd,
                base.daily_loss_limit_pct,
                shared.basis.initial_hl_equity,
                slot_tracker,
                other_arc_pnl,
            ),
            daily_loss: shared_daily_loss,
            halt_gate: shared_halt_gate,
            mtm_store: shared_mtm,
            dms_supervisor: shared_dms,
            order_budget: shared_budget,
            risk_pipeline: shared_pipeline,
            session_eq: shared.session_eq,
            dynamic_max_notional_usd: effective_dynamic_cap,
            consecutive_poll_errors: shared.consecutive_poll_errors,
            consecutive_lease_errors: shared.consecutive_lease_errors,
            consecutive_residual_rejects: shared.consecutive_residual_rejects,
            last_arc_snap: slot_last_arc,
            cached_account,
            arcus_order_rate_limited: shared.arcus_order_rate_limited,
            hl_order_rate_limited: shared.hl_order_rate_limited,
            pending_markouts: slot_markouts,
            last_snapshot_mono_ns: None,
            process_started_mono_ns: shared.process_started_mono_ns,
            skip_basis_persist: true,
        };
        Ok(Self {
            slot,
            shared,
            slot_mid_id,
            dispatched: false,
            tmp_state: Some(tmp_state),
        })
    }

    pub(super) fn state_mut(&mut self) -> &mut LiveMutableState {
        self.tmp_state
            .as_mut()
            .expect("PortfolioSlotLoan state is always present until restore/drop")
    }

    pub(super) fn mark_dispatched(&mut self) {
        self.dispatched = true;
    }

    pub(super) fn is_dispatched(&self) -> bool {
        self.dispatched
    }

    pub(super) fn restore(mut self) {
        self.restore_inner();
    }

    fn restore_inner(&mut self) {
        let Some(mut tmp_state) = self.tmp_state.take() else {
            return;
        };
        if !self.dispatched {
            tmp_state.engine.clear_undispatched_in_flight();
        }
        self.slot.engine = tmp_state.engine;
        self.slot.shm_feed = tmp_state.shm_feed;
        self.slot.pending_markouts = tmp_state.pending_markouts;
        self.slot.last_arc_snap = tmp_state.last_arc_snap;
        self.shared
            .basis
            .update_tracker(self.slot_mid_id, tmp_state.basis.arc);
        self.shared.daily_loss = tmp_state.daily_loss;
        self.shared.halt_gate = tmp_state.halt_gate;
        self.shared.mtm_store = tmp_state.mtm_store;
        self.shared.dms_supervisor = tmp_state.dms_supervisor;
        self.shared.order_budget = tmp_state.order_budget;
        self.shared.risk_pipeline = tmp_state.risk_pipeline;
        self.shared.session_eq = tmp_state.session_eq;
        self.shared.consecutive_poll_errors = tmp_state.consecutive_poll_errors;
        self.shared.consecutive_lease_errors = tmp_state.consecutive_lease_errors;
        self.shared.consecutive_residual_rejects = tmp_state.consecutive_residual_rejects;
        self.shared.arcus_order_rate_limited = tmp_state.arcus_order_rate_limited;
        self.shared.hl_order_rate_limited = tmp_state.hl_order_rate_limited;
    }
}

impl Drop for PortfolioSlotLoan<'_> {
    fn drop(&mut self) {
        self.restore_inner();
    }
}

/// Update MTM equity stop-loss across every portfolio slot, mirror any updated high-water-mark
/// or breach uniformly, and persist the MTM state fail-closed.
pub(super) fn sync_portfolio_mtm_equity(
    slots: &mut [PortfolioSlot],
    mtm_store: &mut MtmStopStore,
    halt_gate: &mut PersistentHaltGate,
    session_eq: f64,
    now_ms: u64,
) -> Result<bool> {
    let mut breached = false;
    for slot in slots.iter_mut() {
        if slot.engine.update_mtm_equity(session_eq) {
            breached = true;
        }
    }
    if let Some(first) = slots.first() {
        persist_mtm_stop(&first.engine, mtm_store)?;
    }
    if breached {
        halt_gate.record_sticky_breach(
            now_ms as i64,
            format!("mtm_equity_stop_loss: session_eq={session_eq:.4}"),
        )?;
    }
    Ok(breached)
}

/// Propagate any post-dispatch MTM stop-loss state update from `chosen_idx` to sibling slots.
pub(super) fn mirror_slot_mtm_state(
    slots: &mut [PortfolioSlot],
    chosen_idx: usize,
    mtm_store: &mut MtmStopStore,
) -> Result<()> {
    let snap = slots
        .get(chosen_idx)
        .and_then(|s| s.engine.mtm_stop_state().cloned());
    if let Some(stop) = snap {
        for (idx, slot) in slots.iter_mut().enumerate() {
            if idx != chosen_idx {
                slot.engine.restore_mtm_stop(stop.clone());
            }
        }
        persist_mtm_stop(&slots[chosen_idx].engine, mtm_store)?;
    }
    Ok(())
}

/// Execute risk gates and live dispatch for `chosen_idx` inside an RAII-protected borrow.
///
/// Guarantees:
/// - `slots[chosen_idx]` and `shared` are ALWAYS restored even if a gate returns `Err` or unwinds.
/// - Single-symbol `handle_canary_shutdown` calls inside gates/dispatch are intercepted via
///   `defer_shutdown_to_portfolio` and returned as [`PortfolioSlotStep::Shutdown`] or `Err` so
///   outer multi-symbol `handle_portfolio_shutdown` ALWAYS cancels ALL sibling markets and disarms
///   account-wide DMS cleanly.
#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_chosen_portfolio_slot(
    p_cfg: &ArcusXyzPortfolioConfig,
    handles: &mut LiveHandles,
    slots: &mut [PortfolioSlot],
    chosen_idx: usize,
    shared: &mut SharedPortfolioState,
    val: Valuation,
    action: BasisAction,
    mids: &BTreeMap<u16, Decimal>,
    total_notional_usd: f64,
    arc_eq_cur: f64,
    hl_eq_cur: f64,
    fetched_mono_ns: u64,
    eval_now_ms: u64,
    lease_ok: bool,
    journal: &BasisJournal,
    exposure_ledger: &Arc<aleph_exec::ExposureReservationLedger>,
    telemetry: Option<&TelemetrySink>,
    session_start_equity: f64,
    gateway: &LiveVenueGateway<SystemClock>,
    pegs: &tokio::sync::watch::Receiver<super::pegs::PegSnapshot>,
    probe: &ShutdownSignalProbe<'_>,
    hb_tracker: &mut PortfolioHeartbeatTracker,
    clock: &SystemClock,
) -> Result<PortfolioSlotStep> {
    let slot_sym = slots[chosen_idx].cfg.arcus_symbol.clone();
    let slot_mid_id = slots[chosen_idx].arc_market.market_id;
    let pre_inv_arc = slots[chosen_idx].engine.inv_arc();
    let pre_inv_xyz = slots[chosen_idx].engine.inv_xyz();
    let slot_pos = pre_inv_arc.abs().max(pre_inv_xyz.abs());
    let slot_mid = mids.get(&slot_mid_id).copied().unwrap_or(Decimal::ZERO);
    let this_slot_notional = (slot_pos * slot_mid).to_f64().unwrap_or(0.0);
    let other_slots_notional = (total_notional_usd - this_slot_notional).max(0.0);
    let account_equity_cap = update_dynamic_equity_cap(
        &mut slots[chosen_idx].engine,
        &slots[chosen_idx].cfg,
        arc_eq_cur,
        hl_eq_cur,
    );
    let effective_dynamic_cap =
        (account_equity_cap.min(p_cfg.portfolio_max_notional_usd) - other_slots_notional).max(0.0);
    slots[chosen_idx]
        .engine
        .set_dynamic_max_notional_usd(Some(effective_dynamic_cap));
    let other_arc_pnl = shared.basis.other_arc_pnl_usd(slot_mid_id, mids)?;

    handles.arc_market = slots[chosen_idx].arc_market.clone();
    handles.hl_market = slots[chosen_idx].hl_market.clone();
    let slot_cfg = slots[chosen_idx].cfg.clone();

    let slot_ctx = LiveStaticCtx {
        handles,
        cfg: &slot_cfg,
        journal,
        exposure_ledger: Arc::clone(exposure_ledger),
        telemetry,
        session_start_equity,
        gateway,
        pegs: pegs.clone(),
        clock,
        shutdown_done: AtomicBool::new(false),
        defer_shutdown_to_portfolio: Some(Mutex::new(None)),
    };

    let mut loan = PortfolioSlotLoan::borrow(
        &mut slots[chosen_idx],
        shared,
        p_cfg,
        handles,
        &val,
        fetched_mono_ns,
        other_arc_pnl,
        effective_dynamic_cap,
        clock,
    )?;

    let exec_res: Result<Option<DispatchLoopStep>> = async {
        let state = loan.state_mut();
        let skip_gates = check_tail_risk_gate(
            &slot_ctx,
            state,
            &val,
            &action,
            eval_now_ms,
            lease_ok,
            false,
        )
        .await?
            || check_adl_delta_gate(&slot_ctx, state, &val, &action, eval_now_ms, lease_ok).await?
            || check_oracle_gate(
                &slot_ctx,
                state,
                &val,
                &action,
                eval_now_ms,
                lease_ok,
                false,
            )
            .await?
            || check_hl_policy_gate(
                &slot_ctx,
                state,
                &val,
                &action,
                eval_now_ms,
                lease_ok,
                false,
            )
            .await?;
        let skip_for_budget = if skip_gates {
            true
        } else {
            evaluate_budget_and_risk_gates(&slot_ctx, state, &val, &action, eval_now_ms, lease_ok)
                .await?
        };
        if skip_for_budget {
            return Ok(None);
        }
        loan.mark_dispatched();
        hb_tracker.record_dispatch();
        tracing::info!(
            symbol = %slot_sym,
            portfolio_notional_usd = (total_notional_usd * 100.0).round() / 100.0,
            "portfolio_dispatch_slot"
        );
        let step = dispatch_live_action(
            &slot_ctx,
            loan.state_mut(),
            &val,
            action,
            eval_now_ms,
            lease_ok,
            probe,
        )
        .await?;
        Ok(Some(step))
    }
    .await;

    // Unconditionally restore slot & shared state BEFORE inspecting `exec_res`, and whenever
    // dispatch ran, persist `shared.basis` and MTM stop state even if `exec_res` returned `Err`
    // (e.g., confirmed Leg-1 Arcus fill followed by Leg-2/unwind failure).
    let was_dispatched = loan.is_dispatched();
    loan.restore();

    let deferred_sig = slot_ctx
        .defer_shutdown_to_portfolio
        .as_ref()
        .and_then(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone());

    if was_dispatched {
        let basis_res = shared.basis.persist(p_cfg);
        let mtm_res = mirror_slot_mtm_state(slots, chosen_idx, &mut shared.mtm_store);
        if exec_res.is_err() {
            if let Err(err) = basis_res {
                tracing::error!(error = %err, "failed to persist portfolio basis after dispatch error");
            }
            if let Err(err) = mtm_res {
                tracing::error!(error = %err, "failed to mirror portfolio MTM stop after dispatch error");
            }
        } else {
            basis_res?;
            mtm_res?;
        }
    }

    let step_opt = exec_res?;

    if let Some(sig) = deferred_sig {
        return Ok(PortfolioSlotStep::Shutdown { signal: sig });
    }
    if matches!(step_opt, Some(DispatchLoopStep::BreakShutdown)) {
        return Ok(PortfolioSlotStep::Shutdown {
            signal: probe
                .active_signal()
                .unwrap_or("slot_break_shutdown")
                .to_owned(),
        });
    }
    let positions_changed = slots[chosen_idx].engine.inv_arc() != pre_inv_arc
        || slots[chosen_idx].engine.inv_xyz() != pre_inv_xyz;
    Ok(PortfolioSlotStep::Continue { positions_changed })
}
