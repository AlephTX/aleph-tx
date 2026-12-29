//! Isolated Track 03 turnover maker defenses: cancel-in-flight latency modeling,
//! per-venue lead-venue adverse move cancel shield, decoupled Lagrangian turnover
//! & Ex-Self pacing, and deterministic SplitMix64 refresh jitter.
//!
//! All state stays strictly scoped to Track 03 (`03_incentive_turnover`) with
//! zero cross-track subsidy and zero `.unwrap()`/`.expect()` in production paths.

mod attribution;
mod capacity;
mod lagrangian;
mod opportunity;
mod shield;
#[cfg(test)]
mod tests;

pub use attribution::{
    DEFAULT_SYMBOL_PNL_WARN_SHARE, Track03AttributionReport, compute_track03_attribution,
};
pub use capacity::{
    Track03CapacityConfig, Track03CapacityReport, Track03CapacityTracker, Track03EntryAdmission,
    Track03PortfolioExposure, validate_track03_capacity_config,
};

pub use lagrangian::{
    ArmWindowObservation, LagrangianControllerConfig, LagrangianTurnoverController,
    keep_exceeds_target_scale, scaled_entry_qty,
};
pub use opportunity::{Track03OpportunityArmSpec, Track03OpportunityScheduler};
pub use shield::{
    DirectionalSweepTracker, LeadVenueCancelShield, LeadVenueCancelShieldConfig,
    RefAnchorObservation, RefWindowAnchor,
};
use std::collections::VecDeque;

use crate::strategy::queue_priority_mm::{QuoteSide, RestingQuote};

/// Snapshot of a recently cancelled resting quote preserving its live interval
/// `[active_at_ms, retired_at_ms)` for late-arriving trade prints.
#[derive(Debug, Clone)]
pub struct Track03RetiredOrder<M> {
    pub order: RestingQuote,
    pub meta: M,
    pub active_at_ms: u64,
    pub sent_at_ms: Option<u64>,
    pub retired_at_ms: u64,
}

/// Record a newly retired resting order into a bounded ring buffer.
pub fn push_retired_order<M>(
    buf: &mut VecDeque<Track03RetiredOrder<M>>,
    cap: usize,
    order: RestingQuote,
    meta: M,
    active_at_ms: u64,
    sent_at_ms: Option<u64>,
    retired_at_ms: u64,
) {
    if retired_at_ms <= active_at_ms || order.qty <= 1e-12 || cap == 0 {
        return;
    }
    while buf.len() >= cap {
        buf.pop_front();
    }
    buf.push_back(Track03RetiredOrder {
        order,
        meta,
        active_at_ms,
        sent_at_ms,
        retired_at_ms,
    });
}

/// Compute filled quantity and update resting queue-ahead for one order against a trade print.
pub fn compute_print_fill_qty(
    resting_side: QuoteSide,
    ord_px: f64,
    ord_qty: f64,
    tol: f64,
    price: f64,
    rem_print: &mut f64,
    queue_ahead: &mut f64,
) -> f64 {
    if *rem_print <= 1e-12 || ord_qty <= 1e-12 {
        return 0.0;
    }
    let trades_through = match resting_side {
        QuoteSide::Ask => price > ord_px + tol,
        QuoteSide::Bid => price < ord_px - tol,
    };
    if trades_through {
        *queue_ahead = 0.0;
        let fill = ord_qty.min(*rem_print);
        *rem_print = (*rem_print - fill).max(0.0);
        fill
    } else if (price - ord_px).abs() <= tol {
        let q = queue_ahead.max(0.0);
        if *rem_print > q {
            let overflow = *rem_print - q;
            *queue_ahead = 0.0;
            let fill = ord_qty.min(overflow);
            *rem_print = (*rem_print - q - fill).max(0.0);
            fill
        } else {
            *queue_ahead = (q - *rem_print).max(0.0);
            *rem_print = 0.0;
            0.0
        }
    } else {
        0.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingCancelEntry {
    client_id: String,
    sent_at_ms: u64,
    effective_at_ms: u64,
}

/// Models finite exchange cancel propagation delay (`cancel_delay_ms`) so
/// resting quotes remain fill-eligible until `effective_at_ms` arrives.
#[derive(Clone, Debug, Default)]
pub struct PendingCancelQueue {
    entries: Vec<PendingCancelEntry>,
}

impl PendingCancelQueue {
    /// Construct an empty cancel-in-flight queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Schedule cancellation for `client_id` taking effect at `now_ms + delay_ms`.
    /// Returns `true` if newly scheduled, `false` if already in flight.
    pub fn schedule(&mut self, client_id: String, now_ms: u64, delay_ms: u64) -> bool {
        if self.entries.iter().any(|e| e.client_id == client_id) {
            return false;
        }
        self.entries.push(PendingCancelEntry {
            client_id,
            sent_at_ms: now_ms,
            effective_at_ms: now_ms.saturating_add(delay_ms),
        });
        true
    }

    /// Drain and return all `(client_id, effective_at_ms)` pairs whose cancel propagation has landed by `now_ms`.
    pub fn drain_due_with_ts(&mut self, now_ms: u64) -> Vec<(String, u64)> {
        let mut due = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if self.entries[i].effective_at_ms <= now_ms {
                let entry = self.entries.swap_remove(i);
                due.push((entry.client_id, entry.effective_at_ms));
            } else {
                i += 1;
            }
        }
        due
    }

    /// Drain and return all `client_id`s whose cancel propagation has landed by `now_ms`.
    pub fn drain_due(&mut self, now_ms: u64) -> Vec<String> {
        self.drain_due_with_ts(now_ms)
            .into_iter()
            .map(|(cid, _)| cid)
            .collect()
    }

    /// Return `true` while a cancel request for `client_id` is still in flight.
    #[must_use]
    pub fn is_pending(&self, client_id: &str) -> bool {
        self.entries.iter().any(|e| e.client_id == client_id)
    }

    /// Return the timestamp when cancellation was sent for `client_id`, if pending.
    #[must_use]
    pub fn sent_at_ms(&self, client_id: &str) -> Option<u64> {
        self.entries
            .iter()
            .find(|e| e.client_id == client_id)
            .map(|e| e.sent_at_ms)
    }

    /// Return `true` iff `event_ms` falls inside `[sent_at_ms, effective_at_ms)` for `client_id`.
    #[must_use]
    pub fn is_cancel_in_flight_at(&self, client_id: &str, event_ms: u64) -> bool {
        self.entries.iter().any(|e| {
            e.client_id == client_id && event_ms >= e.sent_at_ms && event_ms < e.effective_at_ms
        })
    }

    /// Remove `client_id` (e.g. after full fill or external wipe).
    pub fn remove(&mut self, client_id: &str) -> bool {
        if let Some(idx) = self.entries.iter().position(|e| e.client_id == client_id) {
            self.entries.swap_remove(idx);
            true
        } else {
            false
        }
    }

    /// Clear all pending cancel records.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Number of currently pending cancels.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return `true` when no cancels are in flight.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Deterministic SplitMix64 refresh jitter in `0..=max_jitter_ms` to break
/// predictable timer periodicity across quote refreshes.
#[must_use]
pub fn deterministic_jitter_ms(seed: u64, seq: u64, max_jitter_ms: u64) -> u64 {
    if max_jitter_ms == 0 {
        return 0;
    }
    let mut x = seed.wrapping_add(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let span = max_jitter_ms.saturating_add(1);
    x % span
}

pub(crate) struct Track03CostInputs {
    pub closed_notional_usd: f64,
    pub spread_capture_usd: f64,
    pub holding_drift_usd: f64,
    pub passive_exit_pnl_usd: f64,
    pub taker_exit_slippage_usd: f64,
    pub realized_gross_usd: f64,
    pub taker_volume_usd: f64,
    pub maker_fee_bps: f64,
    pub rebate_bps: f64,
    pub taker_fee_bps: f64,
}

/// Pure helper computing Track 03 per-arm cost decomposition metrics in bps and $/M.
#[must_use]
pub(crate) fn compute_track03_cost_decomposition(
    inp: Track03CostInputs,
) -> (f64, f64, f64, f64, f64, f64, f64) {
    let eff_maker_bp = inp.maker_fee_bps - inp.rebate_bps;
    if inp.closed_notional_usd <= 0.0 {
        return (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, eff_maker_bp * 100.0);
    }
    let spread_capture_bps = (inp.spread_capture_usd / inp.closed_notional_usd) * 1e4;
    let holding_drift_bps = (inp.holding_drift_usd / inp.closed_notional_usd) * 1e4;
    let passive_exit_pnl_bps = (inp.passive_exit_pnl_usd / inp.closed_notional_usd) * 1e4;
    let taker_exit_slippage_bps = (inp.taker_exit_slippage_usd / inp.closed_notional_usd) * 1e4;
    let gross_ex_fee_bps = (inp.realized_gross_usd / inp.closed_notional_usd) * 1e4;
    let s = (inp.taker_volume_usd / inp.closed_notional_usd).clamp(0.0, 1.0);
    let fee_cycle_bp = eff_maker_bp * (2.0 - s) + inp.taker_fee_bps * s;
    let net_cost_cycle_bp = fee_cycle_bp - gross_ex_fee_bps;
    let double_sided_usd_per_m = (net_cost_cycle_bp / 2.0) * 100.0;
    (
        spread_capture_bps,
        holding_drift_bps,
        passive_exit_pnl_bps,
        taker_exit_slippage_bps,
        gross_ex_fee_bps,
        s,
        double_sided_usd_per_m,
    )
}

/// Validate capital, loss limits, allowlist, unique symbol IDs, fee invariants, and G4 configs.
pub(crate) fn validate_track03_shadow_config(
    cfg: &crate::strategy::track_shadow::Track03ShadowConfig,
) -> anyhow::Result<()> {
    use anyhow::ensure;
    use std::collections::HashSet;

    if let Some(ref defense_cfg) = cfg.defense {
        defense_cfg.validate()?;
    }
    if let Some(ref cap_cfg) = cfg.capacity {
        validate_track03_capacity_config(cap_cfg)?;
    }
    ensure!(
        cfg.pre_rth_open_cancel_lead_ms <= 3_600_000,
        "pre_rth_open_cancel_lead_ms ({}) must be <= 3_600_000",
        cfg.pre_rth_open_cancel_lead_ms
    );
    ensure!(
        cfg.rth_open_blackout_ms <= 3_600_000,
        "rth_open_blackout_ms ({}) must be <= 3_600_000",
        cfg.rth_open_blackout_ms
    );
    ensure!(
        cfg.capital_usd.is_finite() && cfg.capital_usd > 0.0,
        "capital_usd must be finite and > 0"
    );
    ensure!(
        cfg.daily_loss_limit_pct.is_finite()
            && cfg.daily_loss_limit_pct > 0.0
            && cfg.daily_loss_limit_pct < 1.0,
        "daily_loss_limit_pct must be finite and in (0, 1)"
    );
    ensure!(
        !cfg.allowlisted_symbols.is_empty(),
        "allowlisted_symbols must be non-empty"
    );
    for sym in &cfg.allowlisted_symbols {
        ensure!(
            !sym.trim().is_empty(),
            "allowlisted_symbols must not contain blank entries"
        );
    }
    ensure!(!cfg.arms.is_empty(), "arms must be non-empty");
    if let Some(ref ws_url) = cfg.lighter_public_trades_ws_url {
        let _ = crate::exchanges::lighter::ws_codec::LighterWsEndpoint::explicit(ws_url)?;
    }

    let mut seen_symbol_ids = HashSet::with_capacity(cfg.arms.len());
    let mut seen_lighter_markets = HashSet::with_capacity(cfg.arms.len());
    let mut lighter_exchanges = HashSet::new();
    for arm in &cfg.arms {
        ensure!(
            !arm.symbol.trim().is_empty(),
            "arm.symbol must be non-empty"
        );
        ensure!(
            cfg.allowlisted_symbols.iter().any(|s| s == &arm.symbol),
            "arm symbol '{}' is not in allowlisted_symbols",
            arm.symbol
        );
        ensure!(
            seen_symbol_ids.insert(arm.symbol_id),
            "duplicate arm symbol_id {}",
            arm.symbol_id
        );
        let is_lighter = matches!(
            arm.target_exchange_id,
            crate::config::EXCH_LIGHTER | crate::config::EXCH_LIGHTER_ROBINHOOD
        );
        if let Some(mkt_id) = arm.lighter_market_id {
            ensure!(
                is_lighter,
                "arm '{}' sets lighter_market_id={} but target_exchange_id={} is not Lighter",
                arm.symbol,
                mkt_id,
                arm.target_exchange_id
            );
            ensure!(
                crate::exchanges::lighter::valid_market_id(mkt_id),
                "arm '{}' lighter_market_id {} out of valid Lighter range",
                arm.symbol,
                mkt_id
            );
            ensure!(
                seen_lighter_markets.insert((arm.target_exchange_id, mkt_id)),
                "duplicate lighter_market_id {} on target_exchange_id {}",
                mkt_id,
                arm.target_exchange_id
            );
        }
        if cfg.enable_lighter_public_trades {
            ensure!(
                is_lighter && arm.lighter_market_id.is_some(),
                "arm '{}' requires Lighter target_exchange_id and lighter_market_id when enable_lighter_public_trades = true",
                arm.symbol
            );
            ensure!(
                !arm.lead_cancel_shield
                    .is_some_and(|s| s.require_sweep_surge),
                "arm '{}' lead_cancel_shield.require_sweep_surge is unsupported when enable_lighter_public_trades = true (Lighter public trades are target-venue only)",
                arm.symbol
            );
            lighter_exchanges.insert(arm.target_exchange_id);
        }
        let mut seen_refs = HashSet::with_capacity(arm.ref_exchange_ids.len());
        for &ref_id in &arm.ref_exchange_ids {
            ensure!(
                ref_id != arm.target_exchange_id,
                "arm '{}' ref_exchange_id {} must differ from target_exchange_id",
                arm.symbol,
                ref_id
            );
            ensure!(
                seen_refs.insert(ref_id),
                "arm '{}' duplicate ref_exchange_id {}",
                arm.symbol,
                ref_id
            );
        }
        ensure!(
            arm.maker_fee_bps.is_finite() && arm.maker_fee_bps >= -5.0,
            "arm '{}' maker_fee_bps invalid",
            arm.symbol
        );
        ensure!(
            arm.taker_fee_bps.is_finite() && arm.taker_fee_bps >= 0.0,
            "arm '{}' taker_fee_bps must be finite and >= 0",
            arm.symbol
        );
        ensure!(
            arm.rebate_bps.is_finite() && arm.rebate_bps >= 0.0,
            "arm '{}' rebate_bps must be finite and >= 0",
            arm.symbol
        );
        ensure!(
            arm.queue_ahead_fraction.is_finite() && (0.0..=1.0).contains(&arm.queue_ahead_fraction),
            "arm '{}' queue_ahead_fraction must be in [0, 1]",
            arm.symbol
        );
        ensure!(
            arm.max_l1_depth_fraction.is_finite()
                && arm.max_l1_depth_fraction > 0.0
                && arm.max_l1_depth_fraction <= 1.0,
            "arm '{}' max_l1_depth_fraction must be in (0, 1]",
            arm.symbol
        );
        if let Some(sessions) = &arm.allowed_utc_sessions {
            ensure!(
                !sessions.is_empty(),
                "arm '{}' allowed_utc_sessions must be non-empty when set",
                arm.symbol
            );
        }
        arm.strategy.validate()?;
        ensure!(
            (arm.maker_fee_bps - arm.strategy.maker_fee_bps).abs() <= 1e-9,
            "arm '{}' maker_fee_bps ({}) must match strategy.maker_fee_bps ({})",
            arm.symbol,
            arm.maker_fee_bps,
            arm.strategy.maker_fee_bps
        );
        if let Some(s) = arm.lead_cancel_shield {
            ensure!(
                s.adverse_move_bps.is_finite() && s.adverse_move_bps > 0.0,
                "arm '{}' lead_cancel_shield.adverse_move_bps must be > 0",
                arm.symbol
            );
            ensure!(
                s.half_spread_mult.is_finite() && s.half_spread_mult > 0.0,
                "arm '{}' lead_cancel_shield.half_spread_mult must be > 0",
                arm.symbol
            );
            ensure!(
                s.min_sweep_burst_notional_usd.is_finite() && s.min_sweep_burst_notional_usd >= 0.0,
                "arm '{}' lead_cancel_shield.min_sweep_burst_notional_usd must be >= 0",
                arm.symbol
            );
            ensure!(
                !s.require_sweep_surge
                    || (s.sweep_burst_window_ms > 0 && s.sweep_burst_window_ms <= 1_000),
                "arm '{}' lead_cancel_shield.sweep_burst_window_ms must be in 1..=1000",
                arm.symbol
            );
            ensure!(
                !s.require_sweep_surge
                    || (s.min_sweep_burst_prints > 0 || s.min_sweep_burst_notional_usd > 0.0),
                "arm '{}' lead_cancel_shield with require_sweep_surge requires min_sweep_burst_prints > 0 or min_sweep_burst_notional_usd > 0",
                arm.symbol
            );
            ensure!(
                s.anchor_window_ms > 0 && s.anchor_window_ms <= 1_000,
                "arm '{}' lead_cancel_shield.anchor_window_ms must be in 1..=1000",
                arm.symbol
            );
            ensure!(
                s.lead_l1_collapse_ratio.is_finite()
                    && s.lead_l1_collapse_ratio > 0.0
                    && s.lead_l1_collapse_ratio <= 1.0,
                "arm '{}' lead_cancel_shield.lead_l1_collapse_ratio must be in (0, 1]",
                arm.symbol
            );
        }
        if let Some(c) = arm.lagrangian_controller {
            for (label, opt) in [
                ("max_symbol_turnover_share", c.max_symbol_turnover_share),
                ("max_symbol_pnl_share", c.max_symbol_pnl_share),
            ] {
                if let Some(v) = opt {
                    ensure!(
                        v.is_finite() && v > 0.0 && v <= 1.0,
                        "arm '{}' lagrangian_controller.{label} must be in (0, 1]",
                        arm.symbol
                    );
                }
            }
            if let Some(floor) = c.concentration_quote_taper_floor {
                ensure!(
                    floor.is_finite() && floor > 0.0 && floor <= 1.0,
                    "arm '{}' concentration_quote_taper_floor must be in (0, 1]",
                    arm.symbol
                );
            }
            ensure!(
                c.concentration_penalty_gain.is_finite() && c.concentration_penalty_gain >= 0.0,
                "arm '{}' concentration_penalty_gain must be >= 0",
                arm.symbol
            );
            ensure!(
                c.turnover_ewma_tau_ms.is_finite() && c.turnover_ewma_tau_ms >= 0.0,
                "arm '{}' turnover_ewma_tau_ms must be >= 0",
                arm.symbol
            );
            ensure!(
                c.losing_arm_drag_gain.is_finite() && c.losing_arm_drag_gain >= 0.0,
                "arm '{}' losing_arm_drag_gain must be >= 0",
                arm.symbol
            );
            ensure!(
                c.losing_arm_taper_floor.is_finite()
                    && c.losing_arm_taper_floor > 0.0
                    && c.losing_arm_taper_floor <= 1.0,
                "arm '{}' losing_arm_taper_floor must be in (0, 1]",
                arm.symbol
            );
        }
    }
    if cfg.enable_lighter_public_trades && cfg.lighter_public_trades_ws_url.is_some() {
        ensure!(
            lighter_exchanges.len() == 1,
            "lighter_public_trades_ws_url override requires all arms to share one Lighter target_exchange_id"
        );
    }
    Ok(())
}

#[cfg(test)]
mod print_fill_tests {
    use super::*;

    #[test]
    fn compute_print_fill_qty_trades_through_zeroes_queue_ahead() {
        let mut rem = 5.0;
        let mut qa = 20.0;
        let filled =
            compute_print_fill_qty(QuoteSide::Bid, 100.0, 2.0, 1e-9, 99.5, &mut rem, &mut qa);
        assert!((filled - 2.0).abs() < 1e-12);
        assert_eq!(qa, 0.0, "trades_through must clear residual queue_ahead");
        assert!((rem - 3.0).abs() < 1e-12);

        let mut rem_ask = 1.0;
        let mut qa_ask = 15.0;
        let filled_ask = compute_print_fill_qty(
            QuoteSide::Ask,
            100.0,
            3.0,
            1e-9,
            100.5,
            &mut rem_ask,
            &mut qa_ask,
        );
        assert!((filled_ask - 1.0).abs() < 1e-12);
        assert_eq!(qa_ask, 0.0);
        assert_eq!(rem_ask, 0.0);
    }
}
