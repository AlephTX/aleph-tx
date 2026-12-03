//! Decoupled Lagrangian turnover, concentration, and Ex-Self drag controller for Track 03.

use serde::{Deserialize, Serialize};

fn default_concentration_penalty_gain() -> f64 {
    4.0
}

fn default_concentration_min_portfolio_turnover_usd() -> f64 {
    5_000.0
}

fn default_turnover_ewma_tau_ms() -> f64 {
    60_000.0
}

fn default_losing_arm_drag_gain() -> f64 {
    1.5
}

fn default_losing_arm_taper_floor() -> f64 {
    0.35
}

fn default_keep_size_hysteresis_ratio() -> f64 {
    0.25
}

/// Configuration for Lagrangian pacing of Track 03 turnover, concentration, and Ex-Self drag.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LagrangianControllerConfig {
    /// Desired maker turnover rate (USD/minute) for incentive quota eligibility.
    pub target_turnover_usd_per_min: f64,
    /// Hard isolated Track 03 loss budget (USD).
    pub loss_budget_usd: f64,
    /// Dual-ascent step size controlling how quickly shadow cost adapts.
    pub step_size: f64,
    /// Upper clamp on effective total spread widening (bps).
    pub max_lambda: f64,
    /// Weight mapping loss-budget ratio into upward shadow cost pressure.
    pub loss_penalty_gain: f64,
    /// Optional per-arm soft cap on portfolio maker turnover share in `(0, 1]`.
    #[serde(default)]
    pub max_symbol_turnover_share: Option<f64>,
    /// Optional per-arm soft cap on portfolio positive PnL share in `(0, 1]`.
    #[serde(default)]
    pub max_symbol_pnl_share: Option<f64>,
    /// Multiplier mapping excess concentration share into independent concentration spread widening.
    #[serde(default = "default_concentration_penalty_gain")]
    pub concentration_penalty_gain: f64,
    /// Minimum portfolio turnover (USD) before concentration & Ex-Self caps engage.
    #[serde(default = "default_concentration_min_portfolio_turnover_usd")]
    pub concentration_min_portfolio_turnover_usd: f64,
    /// Optional minimum opening quote-size multiplier in `(0, 1]` under concentration cap.
    /// Defaults to `0.25` when any share cap is enabled, or `1.0` when share caps are disabled.
    #[serde(default)]
    pub concentration_quote_taper_floor: Option<f64>,
    /// Exponential decay time constant (ms) smoothing per-window turnover rate (`0.0` disables smoothing).
    #[serde(default = "default_turnover_ewma_tau_ms")]
    pub turnover_ewma_tau_ms: f64,
    /// Opt-in `Ex-Self` / `Ex-Top1` guard that gently widens & tapers net-losing arms.
    #[serde(default)]
    pub enable_losing_arm_drag_guard: bool,
    /// Gain mapping adverse per-arm drag into spread widening when `enable_losing_arm_drag_guard` is active.
    #[serde(default = "default_losing_arm_drag_gain")]
    pub losing_arm_drag_gain: f64,
    /// Minimum opening quote-size multiplier in `(0, 1]` applied to net-losing drag arms.
    #[serde(default = "default_losing_arm_taper_floor")]
    pub losing_arm_taper_floor: f64,
    /// Relative size hysteresis ratio (`>= 0.0`) before cancelling slightly oversized Keep entries.
    #[serde(default = "default_keep_size_hysteresis_ratio")]
    pub keep_size_hysteresis_ratio: f64,
}

impl Default for LagrangianControllerConfig {
    fn default() -> Self {
        Self {
            target_turnover_usd_per_min: 10_000.0,
            loss_budget_usd: 100.0,
            step_size: 0.25,
            max_lambda: 6.0,
            loss_penalty_gain: 2.0,
            max_symbol_turnover_share: None,
            max_symbol_pnl_share: None,
            concentration_penalty_gain: default_concentration_penalty_gain(),
            concentration_min_portfolio_turnover_usd:
                default_concentration_min_portfolio_turnover_usd(),
            concentration_quote_taper_floor: None,
            turnover_ewma_tau_ms: default_turnover_ewma_tau_ms(),
            enable_losing_arm_drag_guard: false,
            losing_arm_drag_gain: default_losing_arm_drag_gain(),
            losing_arm_taper_floor: default_losing_arm_taper_floor(),
            keep_size_hysteresis_ratio: default_keep_size_hysteresis_ratio(),
        }
    }
}

impl LagrangianControllerConfig {
    /// Resolve concentration quote-taper floor: explicit setting wins, otherwise `0.25` whenever
    /// any concentration cap is configured (or `1.0` when unconfigured).
    #[must_use]
    pub fn effective_concentration_taper_floor(&self) -> f64 {
        if let Some(v) = self.concentration_quote_taper_floor
            && v.is_finite()
            && v > 0.0
            && v <= 1.0
        {
            return v;
        }
        if self.max_symbol_turnover_share.is_some() || self.max_symbol_pnl_share.is_some() {
            0.25
        } else {
            1.0
        }
    }
}

/// Parameter struct for [`LagrangianTurnoverController::observe_arm_window_ewma`].
#[derive(Clone, Copy, Debug)]
pub struct ArmWindowObservation {
    pub dt_ms: u64,
    pub inst_rate_per_min: f64,
    pub realized_loss_usd: f64,
    pub arm_turnover_usd: f64,
    pub port_turnover_usd: f64,
    pub arm_pnl_usd: f64,
    pub port_pos_pnl_usd: f64,
    pub port_total_pnl_usd: f64,
    pub max_arm_pnl_usd: f64,
}

#[derive(Clone, Copy, Debug)]
struct WindowUpdateInput {
    observed_rate: f64,
    realized_loss_usd: f64,
    turnover_share: f64,
    pnl_share: f64,
    portfolio_turnover_usd: f64,
    arm_turnover_usd: f64,
    arm_pnl_usd: f64,
    port_total_pnl_usd: f64,
    max_arm_pnl_usd: f64,
}

/// Dual-variable shadow cost controller adjusting quoting width to balance turnover quotas
/// against isolated Track 03 loss burn, decoupled concentration caps, and Ex-Self drag guards.
#[derive(Clone, Copy, Debug)]
pub struct LagrangianTurnoverController {
    cfg: LagrangianControllerConfig,
    lambda: f64,
    conc_spread_bps: f64,
    drag_spread_bps: f64,
    peak_lambda: f64,
    quote_size_scale: f64,
    ewma_turnover_rate_usd_per_min: f64,
    ewma_initialized: bool,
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
        let non_neg = |v: f64, fb: f64| if v.is_finite() && v >= 0.0 { v } else { fb };
        let share_opt = |opt: Option<f64>| opt.filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0);
        let taper_floor_opt = cfg
            .concentration_quote_taper_floor
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0);
        let drag_floor = if cfg.losing_arm_taper_floor.is_finite()
            && cfg.losing_arm_taper_floor > 0.0
            && cfg.losing_arm_taper_floor <= 1.0
        {
            cfg.losing_arm_taper_floor
        } else {
            default_losing_arm_taper_floor()
        };
        Self {
            cfg: LagrangianControllerConfig {
                target_turnover_usd_per_min: pos(cfg.target_turnover_usd_per_min, 10_000.0),
                loss_budget_usd: pos(cfg.loss_budget_usd, 100.0),
                step_size: pos(cfg.step_size, 0.25),
                max_lambda: pos(cfg.max_lambda, 6.0),
                loss_penalty_gain: pos(cfg.loss_penalty_gain, 2.0),
                max_symbol_turnover_share: share_opt(cfg.max_symbol_turnover_share),
                max_symbol_pnl_share: share_opt(cfg.max_symbol_pnl_share),
                concentration_penalty_gain: non_neg(cfg.concentration_penalty_gain, 4.0),
                concentration_min_portfolio_turnover_usd: non_neg(
                    cfg.concentration_min_portfolio_turnover_usd,
                    5_000.0,
                ),
                concentration_quote_taper_floor: taper_floor_opt,
                turnover_ewma_tau_ms: non_neg(
                    cfg.turnover_ewma_tau_ms,
                    default_turnover_ewma_tau_ms(),
                ),
                enable_losing_arm_drag_guard: cfg.enable_losing_arm_drag_guard,
                losing_arm_drag_gain: non_neg(
                    cfg.losing_arm_drag_gain,
                    default_losing_arm_drag_gain(),
                ),
                losing_arm_taper_floor: drag_floor,
                keep_size_hysteresis_ratio: non_neg(
                    cfg.keep_size_hysteresis_ratio,
                    default_keep_size_hysteresis_ratio(),
                ),
            },
            lambda: 0.0,
            conc_spread_bps: 0.0,
            drag_spread_bps: 0.0,
            peak_lambda: 0.0,
            quote_size_scale: 1.0,
            ewma_turnover_rate_usd_per_min: 0.0,
            ewma_initialized: false,
        }
    }

    /// Update dual shadow cost from realized turnover rate and cumulative Track 03 loss (>= 0).
    pub fn observe_window(&mut self, observed_turnover_usd_per_min: f64, realized_loss_usd: f64) {
        self.observe_window_with_concentration(
            observed_turnover_usd_per_min,
            realized_loss_usd,
            0.0,
            0.0,
            0.0,
        );
    }

    /// Observe window computing `turnover_share` & `pnl_share` without EWMA or Ex-Top1 drag.
    pub fn observe_arm_window(
        &mut self,
        rate_per_min: f64,
        realized_loss_usd: f64,
        arm_turnover_usd: f64,
        port_turnover_usd: f64,
        arm_pnl_usd: f64,
        port_pos_pnl_usd: f64,
    ) {
        self.observe_arm_window_ewma(ArmWindowObservation {
            dt_ms: 0,
            inst_rate_per_min: rate_per_min,
            realized_loss_usd,
            arm_turnover_usd,
            port_turnover_usd,
            arm_pnl_usd,
            port_pos_pnl_usd,
            port_total_pnl_usd: port_pos_pnl_usd,
            max_arm_pnl_usd: arm_pnl_usd.max(0.0),
        });
    }

    /// Observe window with optional `60s` EWMA turnover smoothing, decoupled concentration cap,
    /// and `Ex-Top1` net-losing arm drag guard.
    pub fn observe_arm_window_ewma(&mut self, obs: ArmWindowObservation) {
        if !obs.inst_rate_per_min.is_finite() || !obs.realized_loss_usd.is_finite() {
            self.fail_safe_saturate();
            return;
        }
        let effective_rate = if obs.dt_ms > 0 && self.cfg.turnover_ewma_tau_ms > 0.0 {
            let alpha =
                (1.0 - (-(obs.dt_ms as f64) / self.cfg.turnover_ewma_tau_ms).exp()).clamp(0.0, 1.0);
            let next = if self.ewma_initialized {
                (1.0 - alpha) * self.ewma_turnover_rate_usd_per_min + alpha * obs.inst_rate_per_min
            } else {
                obs.inst_rate_per_min
            };
            self.ewma_turnover_rate_usd_per_min = next;
            self.ewma_initialized = true;
            next
        } else {
            self.ewma_turnover_rate_usd_per_min = obs.inst_rate_per_min;
            self.ewma_initialized = true;
            obs.inst_rate_per_min
        };

        let t_share = if obs.port_turnover_usd > 0.0 {
            obs.arm_turnover_usd / obs.port_turnover_usd
        } else {
            0.0
        };
        let p_share = if obs.port_pos_pnl_usd > 0.0 {
            obs.arm_pnl_usd.max(0.0) / obs.port_pos_pnl_usd
        } else {
            0.0
        };
        self.apply_updates(WindowUpdateInput {
            observed_rate: effective_rate,
            realized_loss_usd: obs.realized_loss_usd,
            turnover_share: t_share,
            pnl_share: p_share,
            portfolio_turnover_usd: obs.port_turnover_usd,
            arm_turnover_usd: obs.arm_turnover_usd,
            arm_pnl_usd: obs.arm_pnl_usd,
            port_total_pnl_usd: obs.port_total_pnl_usd,
            max_arm_pnl_usd: obs.max_arm_pnl_usd,
        });
    }

    /// Update dual shadow cost and decoupled concentration taper from turnover, loss, and share.
    pub fn observe_window_with_concentration(
        &mut self,
        observed_turnover_usd_per_min: f64,
        realized_loss_usd: f64,
        turnover_share: f64,
        pnl_share: f64,
        portfolio_turnover_usd: f64,
    ) {
        if !observed_turnover_usd_per_min.is_finite() || !realized_loss_usd.is_finite() {
            self.fail_safe_saturate();
            return;
        }
        self.apply_updates(WindowUpdateInput {
            observed_rate: observed_turnover_usd_per_min,
            realized_loss_usd,
            turnover_share,
            pnl_share,
            portfolio_turnover_usd,
            arm_turnover_usd: portfolio_turnover_usd * turnover_share.max(0.0),
            arm_pnl_usd: 0.0,
            port_total_pnl_usd: 0.0,
            max_arm_pnl_usd: 0.0,
        });
    }

    fn fail_safe_saturate(&mut self) {
        self.lambda = self.cfg.max_lambda;
        self.peak_lambda = self.cfg.max_lambda;
        self.quote_size_scale = self.cfg.effective_concentration_taper_floor();
    }

    fn apply_updates(&mut self, upd: WindowUpdateInput) {
        let loss_ratio =
            (upd.realized_loss_usd.max(0.0) / self.cfg.loss_budget_usd).clamp(0.0, 2.0);
        let turnover_gap = (upd.observed_rate - self.cfg.target_turnover_usd_per_min)
            / self.cfg.target_turnover_usd_per_min;
        let grad = self.cfg.loss_penalty_gain * (loss_ratio - 0.5) + turnover_gap;
        self.lambda = (self.lambda + self.cfg.step_size * grad).clamp(0.0, self.cfg.max_lambda);

        // Decoupled concentration term: never canceled by negative `(loss_ratio - 0.5) + turnover_gap`.
        let mut excess_share = 0.0_f64;
        if upd.portfolio_turnover_usd.is_finite()
            && upd.portfolio_turnover_usd >= self.cfg.concentration_min_portfolio_turnover_usd
        {
            if let Some(cap) = self.cfg.max_symbol_turnover_share
                && upd.turnover_share.is_finite()
            {
                excess_share = excess_share.max((upd.turnover_share - cap).max(0.0));
            }
            if let Some(cap) = self.cfg.max_symbol_pnl_share
                && upd.pnl_share.is_finite()
            {
                excess_share = excess_share.max((upd.pnl_share - cap).max(0.0));
            }
        }
        if excess_share > 0.0 {
            self.conc_spread_bps = (self.conc_spread_bps
                + self.cfg.step_size * self.cfg.concentration_penalty_gain * excess_share)
                .clamp(0.0, self.cfg.max_lambda);
        } else {
            self.conc_spread_bps = (self.conc_spread_bps - self.cfg.step_size * 0.25).max(0.0);
        }

        let floor = self
            .cfg
            .effective_concentration_taper_floor()
            .clamp(0.01, 1.0);
        let conc_scale = if excess_share <= 0.0 {
            1.0
        } else {
            let frac = (excess_share / 0.20).clamp(0.0, 1.0);
            (1.0 - frac * (1.0 - floor)).clamp(floor, 1.0)
        };

        // Optional Ex-Top1 losing-arm drag guard: only engages when portfolio excluding Top1 <= 0.
        let mut drag_scale = 1.0_f64;
        if self.cfg.enable_losing_arm_drag_guard
            && upd.portfolio_turnover_usd.is_finite()
            && upd.portfolio_turnover_usd >= self.cfg.concentration_min_portfolio_turnover_usd
            && upd.arm_pnl_usd.is_finite()
            && upd.port_total_pnl_usd.is_finite()
            && upd.max_arm_pnl_usd.is_finite()
        {
            let ex_top1_pnl = upd.port_total_pnl_usd - upd.max_arm_pnl_usd.max(0.0);
            if upd.arm_pnl_usd < 0.0 && ex_top1_pnl <= 0.0 {
                let loss_drag =
                    (-upd.arm_pnl_usd / (upd.arm_turnover_usd.max(100.0) * 1e-4)).clamp(0.0, 3.0);
                self.drag_spread_bps = (self.drag_spread_bps
                    + self.cfg.step_size * self.cfg.losing_arm_drag_gain * loss_drag)
                    .clamp(0.0, self.cfg.max_lambda);
                let d_floor = self.cfg.losing_arm_taper_floor.clamp(0.10, 1.0);
                drag_scale = (1.0 - (loss_drag / 3.0) * (1.0 - d_floor)).clamp(d_floor, 1.0);
            } else {
                self.drag_spread_bps = (self.drag_spread_bps - self.cfg.step_size * 0.25).max(0.0);
            }
        } else {
            self.drag_spread_bps = 0.0;
        }

        self.quote_size_scale = conc_scale.min(drag_scale);
        self.peak_lambda = self.peak_lambda.max(self.spread_adjustment_bps());
    }

    /// Effective total Lagrangian dual multiplier / widening (`lambda + conc + drag`, clamped).
    #[must_use]
    pub fn lambda(&self) -> f64 {
        self.spread_adjustment_bps()
    }

    /// Decoupled concentration-only spread widening component (bps >= 0).
    #[must_use]
    pub fn conc_spread_bps(&self) -> f64 {
        self.conc_spread_bps
    }

    /// Decoupled `Ex-Self` losing-arm drag spread widening component (bps >= 0).
    #[must_use]
    pub fn drag_spread_bps(&self) -> f64 {
        self.drag_spread_bps
    }

    /// Smoothed turnover rate (USD/minute) tracked by the controller.
    #[must_use]
    pub fn ewma_turnover_rate_usd_per_min(&self) -> f64 {
        self.ewma_turnover_rate_usd_per_min
    }

    /// Largest observed effective dual multiplier since the controller started.
    #[must_use]
    pub fn peak_lambda(&self) -> f64 {
        self.peak_lambda
    }

    /// Current opening quote-size multiplier in `(0, 1]` from concentration & drag pacing.
    #[must_use]
    pub fn quote_size_scale(&self) -> f64 {
        self.quote_size_scale
    }

    /// Relative size hysteresis band (`>= 0.0`) for keeping existing risk-increasing quotes.
    #[must_use]
    pub fn keep_size_hysteresis_ratio(&self) -> f64 {
        if self.cfg.keep_size_hysteresis_ratio.is_finite()
            && self.cfg.keep_size_hysteresis_ratio >= 0.0
        {
            self.cfg.keep_size_hysteresis_ratio
        } else {
            0.0
        }
    }

    /// Extra half-spread widening (bps) induced by current dual shadow price.
    #[must_use]
    pub fn spread_adjustment_bps(&self) -> f64 {
        (self.lambda + self.conc_spread_bps + self.drag_spread_bps).clamp(0.0, self.cfg.max_lambda)
    }

    /// Return `true` when isolated Track 03 realized loss reached or exceeded budget.
    #[must_use]
    pub fn loss_budget_exhausted(&self, realized_loss_usd: f64) -> bool {
        !realized_loss_usd.is_finite() || realized_loss_usd >= self.cfg.loss_budget_usd
    }
}

/// Compute quantized opening quote quantity under `combined_scale` in `[0, 1]`.
#[must_use]
pub fn scaled_entry_qty(base_qty: f64, combined_scale: f64, lot_size: f64) -> f64 {
    let s = combined_scale.clamp(0.0, 1.0);
    if s < 1.0 {
        crate::strategy::queue_priority_mm::quantize_down(base_qty * s, lot_size)
    } else {
        base_qty
    }
}

/// Return `true` when a resting risk-increasing quote exceeds its hysteresis-adjusted target
/// size or falls below min notional.
#[must_use]
pub fn keep_exceeds_target_scale(
    qty: f64,
    base_qty: f64,
    price: f64,
    combined_scale: f64,
    lot_size: f64,
    min_notional_usd: f64,
    hysteresis_ratio: f64,
) -> bool {
    let target_qty = scaled_entry_qty(base_qty, combined_scale, lot_size);
    let hyst = if hysteresis_ratio.is_finite() && hysteresis_ratio >= 0.0 {
        hysteresis_ratio
    } else {
        0.0
    };
    target_qty <= 0.0
        || target_qty * price < min_notional_usd
        || qty > target_qty * (1.0 + hyst) + 1e-12
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_exceeds_target_scale_respects_hysteresis_and_min_notional() {
        assert!(!keep_exceeds_target_scale(
            1.0, 1.0, 100.0, 0.85, 0.01, 10.0, 0.25
        ));
        assert!(keep_exceeds_target_scale(
            1.0, 1.0, 100.0, 0.79, 0.01, 10.0, 0.25
        ));
        assert!(keep_exceeds_target_scale(
            0.5, 1.0, 10.0, 0.50, 0.01, 10.0, 0.25
        ));
        assert!(keep_exceeds_target_scale(
            0.5, 1.0, 100.0, 0.0, 0.01, 10.0, 0.25
        ));
    }
}
