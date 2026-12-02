//! Isolated Track 03 turnover maker defenses: cancel-in-flight latency modeling,
//! lead-venue adverse move cancel shield, Lagrangian turnover pacing, and
//! deterministic SplitMix64 refresh jitter.
//!
//! All state stays strictly scoped to Track 03 (`03_incentive_turnover`) with
//! zero cross-track subsidy and zero `.unwrap()`/`.expect()` in production paths.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingCancelEntry {
    client_id: String,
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
            effective_at_ms: now_ms.saturating_add(delay_ms),
        });
        true
    }

    /// Drain and return all `client_id`s whose cancel propagation has landed by `now_ms`.
    pub fn drain_due(&mut self, now_ms: u64) -> Vec<String> {
        let mut due = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if self.entries[i].effective_at_ms <= now_ms {
                let entry = self.entries.swap_remove(i);
                due.push(entry.client_id);
            } else {
                i += 1;
            }
        }
        due
    }

    /// Return `true` while a cancel request for `client_id` is still in flight.
    #[must_use]
    pub fn is_pending(&self, client_id: &str) -> bool {
        self.entries.iter().any(|e| e.client_id == client_id)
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

/// Configuration for the Track 03 lead-venue adverse move cancel shield.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeadVenueCancelShieldConfig {
    /// Minimum adverse move on reference venue (bps) that triggers quote cancel.
    pub adverse_move_bps: f64,
    /// Minimum valid reference mid price required before computing relative bps.
    pub min_ref_mid: f64,
}

impl Default for LeadVenueCancelShieldConfig {
    fn default() -> Self {
        Self {
            adverse_move_bps: 1.5,
            min_ref_mid: 1e-6,
        }
    }
}

/// Triggers defensive cancel when a faster lead venue reprices adversely against
/// resting Track 03 bid or ask quotes.
#[derive(Clone, Copy, Debug)]
pub struct LeadVenueCancelShield {
    cfg: LeadVenueCancelShieldConfig,
}

impl Default for LeadVenueCancelShield {
    fn default() -> Self {
        Self::new(LeadVenueCancelShieldConfig::default())
    }
}

impl LeadVenueCancelShield {
    #[must_use]
    pub fn new(cfg: LeadVenueCancelShieldConfig) -> Self {
        let thr = if cfg.adverse_move_bps.is_finite() && cfg.adverse_move_bps > 0.0 {
            cfg.adverse_move_bps
        } else {
            1.5
        };
        let min_mid = if cfg.min_ref_mid.is_finite() && cfg.min_ref_mid > 0.0 {
            cfg.min_ref_mid
        } else {
            1e-6
        };
        Self {
            cfg: LeadVenueCancelShieldConfig {
                adverse_move_bps: thr,
                min_ref_mid: min_mid,
            },
        }
    }

    /// Adverse move magnitude (bps >= 0) against a bid (drop) or ask (rise).
    #[must_use]
    pub fn adverse_move_bps(&self, is_bid: bool, prev_ref_mid: f64, cur_ref_mid: f64) -> f64 {
        if !prev_ref_mid.is_finite()
            || !cur_ref_mid.is_finite()
            || prev_ref_mid < self.cfg.min_ref_mid
            || cur_ref_mid < self.cfg.min_ref_mid
        {
            return 0.0;
        }
        let rel = if is_bid {
            (prev_ref_mid - cur_ref_mid) / prev_ref_mid
        } else {
            (cur_ref_mid - prev_ref_mid) / prev_ref_mid
        };
        (rel * 1e4).max(0.0)
    }

    /// Return `true` when reference venue fell far enough to threaten resting bids.
    #[must_use]
    pub fn should_cancel_bid(&self, prev_ref_mid: f64, cur_ref_mid: f64) -> bool {
        self.adverse_move_bps(true, prev_ref_mid, cur_ref_mid) >= self.cfg.adverse_move_bps
    }

    /// Return `true` when reference venue rallied far enough to threaten resting asks.
    #[must_use]
    pub fn should_cancel_ask(&self, prev_ref_mid: f64, cur_ref_mid: f64) -> bool {
        self.adverse_move_bps(false, prev_ref_mid, cur_ref_mid) >= self.cfg.adverse_move_bps
    }
}

/// Configuration for Lagrangian pacing of Track 03 turnover within its loss budget.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LagrangianControllerConfig {
    /// Desired maker turnover rate (USD/minute) for incentive quota eligibility.
    pub target_turnover_usd_per_min: f64,
    /// Hard isolated Track 03 loss budget (USD).
    pub loss_budget_usd: f64,
    /// Dual-ascent step size controlling how quickly shadow cost adapts.
    pub step_size: f64,
    /// Upper clamp on dual multiplier `lambda` (and spread widening bps).
    pub max_lambda: f64,
    /// Weight mapping loss-budget ratio into upward shadow cost pressure.
    pub loss_penalty_gain: f64,
}

impl Default for LagrangianControllerConfig {
    fn default() -> Self {
        Self {
            target_turnover_usd_per_min: 10_000.0,
            loss_budget_usd: 100.0,
            step_size: 0.25,
            max_lambda: 6.0,
            loss_penalty_gain: 2.0,
        }
    }
}

/// Dual-variable shadow cost controller adjusting quoting width to balance
/// turnover quotas against isolated Track 03 loss burn.
#[derive(Clone, Copy, Debug)]
pub struct LagrangianTurnoverController {
    cfg: LagrangianControllerConfig,
    lambda: f64,
}

impl Default for LagrangianTurnoverController {
    fn default() -> Self {
        Self::new(LagrangianControllerConfig::default())
    }
}

impl LagrangianTurnoverController {
    #[must_use]
    pub fn new(cfg: LagrangianControllerConfig) -> Self {
        let pos = |v: f64, fb: f64| if v.is_finite() && v > 0.0 { v } else { fb };
        Self {
            cfg: LagrangianControllerConfig {
                target_turnover_usd_per_min: pos(cfg.target_turnover_usd_per_min, 10_000.0),
                loss_budget_usd: pos(cfg.loss_budget_usd, 100.0),
                step_size: pos(cfg.step_size, 0.25),
                max_lambda: pos(cfg.max_lambda, 6.0),
                loss_penalty_gain: pos(cfg.loss_penalty_gain, 2.0),
            },
            lambda: 0.0,
        }
    }

    /// Update dual shadow cost from realized turnover rate and cumulative Track 03 loss (>= 0).
    pub fn observe_window(&mut self, observed_turnover_usd_per_min: f64, realized_loss_usd: f64) {
        if !observed_turnover_usd_per_min.is_finite() || !realized_loss_usd.is_finite() {
            self.lambda = self.cfg.max_lambda;
            return;
        }
        let loss_ratio = (realized_loss_usd.max(0.0) / self.cfg.loss_budget_usd).clamp(0.0, 2.0);
        let turnover_gap = (observed_turnover_usd_per_min - self.cfg.target_turnover_usd_per_min)
            / self.cfg.target_turnover_usd_per_min;
        let grad = self.cfg.loss_penalty_gain * (loss_ratio - 0.5) + turnover_gap;
        self.lambda = (self.lambda + self.cfg.step_size * grad).clamp(0.0, self.cfg.max_lambda);
    }

    /// Current non-negative Lagrangian dual multiplier `lambda`.
    #[must_use]
    pub fn lambda(&self) -> f64 {
        self.lambda
    }

    /// Extra half-spread widening (bps) induced by current dual shadow price.
    #[must_use]
    pub fn spread_adjustment_bps(&self) -> f64 {
        self.lambda
    }

    /// Return `true` when isolated Track 03 realized loss reached or exceeded budget.
    #[must_use]
    pub fn loss_budget_exhausted(&self, realized_loss_usd: f64) -> bool {
        !realized_loss_usd.is_finite() || realized_loss_usd >= self.cfg.loss_budget_usd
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

    let mut seen_symbol_ids = HashSet::with_capacity(cfg.arms.len());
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
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::queue_priority_mm::QueuePriorityMmConfig;
    use crate::strategy::track_shadow::{
        Track03ArmShadowConfig, Track03ShadowConfig, Track03ShadowSession, Track03Touch,
        Track03TradePrintInput, UtcSession,
    };

    #[test]
    fn pending_cancel_queue_tracks_in_flight_and_drains_on_due_timestamp() {
        let mut q = PendingCancelQueue::new();
        assert!(q.is_empty());
        assert!(q.schedule("b0_1".to_string(), 1_000, 50));
        assert!(!q.schedule("b0_1".to_string(), 1_010, 50));
        assert!(q.schedule("a0_2".to_string(), 1_020, 50));
        assert!(q.is_pending("b0_1"));
        assert_eq!(q.len(), 2);

        assert!(q.drain_due(1_049).is_empty());
        assert_eq!(q.drain_due(1_050), vec!["b0_1".to_string()]);
        assert!(!q.is_pending("b0_1"));
        assert_eq!(q.len(), 1);
        assert!(q.remove("a0_2"));
        assert!(q.is_empty());
    }

    #[test]
    fn lead_venue_cancel_shield_detects_directional_adverse_moves() {
        let shield = LeadVenueCancelShield::new(LeadVenueCancelShieldConfig {
            adverse_move_bps: 2.0,
            min_ref_mid: 1.0,
        });
        assert!(!shield.should_cancel_bid(100.0, 99.99)); // 1 bps down
        assert!(shield.should_cancel_bid(100.0, 99.97)); // 3 bps down
        assert!(!shield.should_cancel_ask(100.0, 99.97)); // favorable for ask
        assert!(shield.should_cancel_ask(100.0, 100.03)); // 3 bps up
        assert_eq!(shield.adverse_move_bps(true, f64::NAN, 100.0), 0.0);
    }

    #[test]
    fn lagrangian_controller_and_deterministic_jitter_behave_bounds_safely() {
        let mut ctrl = LagrangianTurnoverController::default();
        assert_eq!(ctrl.lambda(), 0.0);
        ctrl.observe_window(15_000.0, 90.0);
        assert!(ctrl.spread_adjustment_bps() > 0.0);
        assert!(!ctrl.loss_budget_exhausted(90.0));
        assert!(ctrl.loss_budget_exhausted(100.0));

        assert_eq!(deterministic_jitter_ms(42, 7, 0), 0);
        let a = deterministic_jitter_ms(42, 7, 25);
        let b = deterministic_jitter_ms(42, 7, 25);
        assert_eq!(a, b);
        assert!(a <= 25);
    }

    fn t3_session_with_delay(cancel_delay_ms: u64) -> Track03ShadowSession {
        let cfg = Track03ShadowConfig {
            capital_usd: 10_000.0,
            daily_loss_limit_pct: 0.05,
            daily_loss_state_path: None,
            allowlisted_symbols: vec!["AAPL".to_string()],
            arms: vec![Track03ArmShadowConfig {
                symbol: "AAPL".to_string(),
                symbol_id: 1006,
                target_exchange_id: 2,
                ref_exchange_ids: vec![7],
                maker_fee_bps: 0.0,
                taker_fee_bps: 0.0,
                rebate_bps: 0.0,
                queue_ahead_fraction: 0.0,
                allowed_utc_sessions: Some(vec![
                    UtcSession::OvernightAsia,
                    UtcSession::UsExtended,
                    UtcSession::Weekend,
                    UtcSession::UsRth,
                ]),
                account_fee_status: "public_tier0_unverified".to_string(),
                ioc_exit_delay_ms: 0,
                cancel_delay_ms,
                max_l1_depth_fraction: 0.50,
                strategy: QueuePriorityMmConfig {
                    tick_size: 0.01,
                    lot_size: 0.01,
                    min_notional_usd: 10.0,
                    maker_fee_bps: 0.0,
                    quote_notional_usd: 200.0,
                    max_position_notional_usd: 400.0,
                    ladder_levels: 1,
                    min_penny_spread_ticks: 99,
                    min_entry_edge_bps: 0.10,
                    lead_cancel_threshold_bps: 1.50,
                    max_queue_keep_ticks: 3,
                    sweep_print_pull_ratio: 0.75,
                    sweep_cooldown_ms: 1_200,
                    submit_rtt_ms: 0.0,
                    as_inventory_skew_gamma: 2.0,
                    vol_spread_mult: 0.5,
                    directional_markout_skew_mult: 1.0,
                    quiet_regime_min_spread_to_vol: 0.80,
                    quiet_regime_max_entry_vol_bps: None,
                    max_book_age_ms: 5_000,
                    max_session_loss_usd: 50.0,
                    max_inventory_hold_ms: 15_000,
                    require_fresh_reference: false,
                    ..QueuePriorityMmConfig::default()
                },
                ..Track03ArmShadowConfig::default()
            }],
            defense: None,
            declared_end_ms: None,
            terminal_drain_ms: None,
        };
        Track03ShadowSession::new(cfg, 20_500).expect("valid Track 03 shadow session")
    }

    #[test]
    fn track03_shadow_cancel_delay_models_in_flight_toxic_fill() {
        let run = |delay_ms: u64| {
            let mut sess = t3_session_with_delay(delay_ms);
            // Reference quote establishes lead mid = 100.00.
            let _ = sess.on_reference_touch(
                1006,
                7,
                1_000,
                Track03Touch {
                    bid: 99.95,
                    ask: 100.05,
                    bid_sz: 50.0,
                    ask_sz: 50.0,
                    recv_ms: 1_000,
                },
            );
            // Target quote places Bid@99.95 / Ask@100.05.
            let step1 = sess
                .on_target_bbo(
                    1006,
                    1_010,
                    Track03Touch {
                        bid: 99.95,
                        ask: 100.05,
                        bid_sz: 50.0,
                        ask_sz: 50.0,
                        recv_ms: 1_010,
                    },
                    20_500,
                )
                .expect("step1 ok")
                .expect("step1 active");
            assert!(step1.placed >= 1, "expected initial resting quote");
            // Adverse reference jump down to 99.70 triggers Cancel on resting Bid at t=2_000.
            let _ = sess.on_reference_touch(
                1006,
                7,
                2_000,
                Track03Touch {
                    bid: 99.65,
                    ask: 99.75,
                    bid_sz: 50.0,
                    ask_sz: 50.0,
                    recv_ms: 2_000,
                },
            );
            let step2 = sess
                .on_target_bbo(
                    1006,
                    2_000,
                    Track03Touch {
                        bid: 99.95,
                        ask: 100.05,
                        bid_sz: 50.0,
                        ask_sz: 50.0,
                        recv_ms: 2_000,
                    },
                    20_500,
                )
                .expect("step2 ok")
                .expect("step2 active");
            assert!(step2.cancelled >= 1, "expected adverse lead move cancel");
            // Toxic sell trade trades through 99.95 at t=2_020 (before 50ms cancel arrives).
            let _ = sess.on_trade_print(Track03TradePrintInput {
                symbol_id: 1006,
                now_ms: 2_020,
                price: 99.90,
                size: 10.0,
                is_buy_aggressor: false,
                recv_ms: 2_020,
                utc_day: 20_500,
            });
            sess.report()
        };

        let zero_report = run(0);
        assert_eq!(zero_report.cancel_in_flight_toxic_fills, 0);

        let delayed_report = run(50);
        assert!(
            delayed_report.cancel_in_flight_toxic_fills >= 1,
            "expected at least one cancel-in-flight toxic fill when cancel_delay_ms=50, got {:?}",
            delayed_report.cancel_in_flight_toxic_fills
        );
    }
}
