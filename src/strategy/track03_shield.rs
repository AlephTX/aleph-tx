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

const SWEEP_TRACKER_CAP: usize = 32;

/// Fixed-capacity zero-allocation directional aggressive print burst tracker.
#[derive(Clone, Copy, Debug)]
pub struct DirectionalSweepTracker {
    buy_aggressor: [(u64, f64); SWEEP_TRACKER_CAP],
    buy_head: usize,
    sell_aggressor: [(u64, f64); SWEEP_TRACKER_CAP],
    sell_head: usize,
}

impl Default for DirectionalSweepTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectionalSweepTracker {
    /// Construct an empty zero-allocation sweep tracker.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buy_aggressor: [(0, 0.0); SWEEP_TRACKER_CAP],
            buy_head: 0,
            sell_aggressor: [(0, 0.0); SWEEP_TRACKER_CAP],
            sell_head: 0,
        }
    }

    /// Record a public aggressive print into the matching directional ring buffer.
    pub fn record(&mut self, now_ms: u64, is_buy_aggressor: bool, notional_usd: f64) {
        if now_ms == 0 || !notional_usd.is_finite() || notional_usd <= 0.0 {
            return;
        }
        if is_buy_aggressor {
            self.buy_aggressor[self.buy_head] = (now_ms, notional_usd);
            self.buy_head = (self.buy_head + 1) % SWEEP_TRACKER_CAP;
        } else {
            self.sell_aggressor[self.sell_head] = (now_ms, notional_usd);
            self.sell_head = (self.sell_head + 1) % SWEEP_TRACKER_CAP;
        }
    }

    /// Return `(burst_notional_usd, print_count)` over `[now_ms - window_ms, now_ms]`
    /// threatening resting bids (`sell_aggressor`) or resting asks (`buy_aggressor`).
    #[must_use]
    pub fn burst_stats(&self, now_ms: u64, window_ms: u64, is_bid_threat: bool) -> (f64, u32) {
        let buf = if is_bid_threat {
            &self.sell_aggressor
        } else {
            &self.buy_aggressor
        };
        let mut notional = 0.0_f64;
        let mut count = 0_u32;
        for &(ts, val) in buf {
            if ts > 0 && ts <= now_ms && now_ms.saturating_sub(ts) <= window_ms {
                notional += val;
                count = count.saturating_add(1);
            }
        }
        (notional, count)
    }
}

fn default_half_spread_mult() -> f64 {
    1.0
}

fn default_sweep_burst_window_ms() -> u64 {
    500
}

fn default_min_sweep_burst_prints() -> u32 {
    1
}

/// Configuration for the Track 03 lead-venue adverse move cancel shield.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeadVenueCancelShieldConfig {
    /// Minimum adverse move on reference venue (bps) that triggers quote cancel.
    pub adverse_move_bps: f64,
    /// Minimum valid reference mid price required before computing relative bps.
    pub min_ref_mid: f64,
    /// Require the adverse lead move to also exceed `half_spread_mult * target_half_spread_bps`.
    #[serde(default)]
    pub require_exceed_target_half_spread: bool,
    /// Multiplier applied to target L1 half-spread when `require_exceed_target_half_spread` is enabled.
    #[serde(default = "default_half_spread_mult")]
    pub half_spread_mult: f64,
    /// Require an accompanying directional aggressive print burst on the target venue.
    #[serde(default)]
    pub require_sweep_surge: bool,
    /// Lookback window (ms) for directional sweep burst detection.
    #[serde(default = "default_sweep_burst_window_ms")]
    pub sweep_burst_window_ms: u64,
    /// Minimum directional sweep notional (USD) inside `sweep_burst_window_ms`.
    #[serde(default)]
    pub min_sweep_burst_notional_usd: f64,
    /// Minimum directional aggressive print count inside `sweep_burst_window_ms`.
    #[serde(default = "default_min_sweep_burst_prints")]
    pub min_sweep_burst_prints: u32,
}

impl Default for LeadVenueCancelShieldConfig {
    fn default() -> Self {
        Self {
            adverse_move_bps: 1.5,
            min_ref_mid: 1e-6,
            require_exceed_target_half_spread: false,
            half_spread_mult: default_half_spread_mult(),
            require_sweep_surge: false,
            sweep_burst_window_ms: default_sweep_burst_window_ms(),
            min_sweep_burst_notional_usd: 0.0,
            min_sweep_burst_prints: default_min_sweep_burst_prints(),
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
        let hs_mult = if cfg.half_spread_mult.is_finite() && cfg.half_spread_mult > 0.0 {
            cfg.half_spread_mult
        } else {
            1.0
        };
        let sweep_notional = if cfg.min_sweep_burst_notional_usd.is_finite()
            && cfg.min_sweep_burst_notional_usd >= 0.0
        {
            cfg.min_sweep_burst_notional_usd
        } else {
            0.0
        };
        Self {
            cfg: LeadVenueCancelShieldConfig {
                adverse_move_bps: thr,
                min_ref_mid: min_mid,
                require_exceed_target_half_spread: cfg.require_exceed_target_half_spread,
                half_spread_mult: hs_mult,
                require_sweep_surge: cfg.require_sweep_surge,
                sweep_burst_window_ms: cfg.sweep_burst_window_ms.max(1),
                min_sweep_burst_notional_usd: sweep_notional,
                min_sweep_burst_prints: cfg.min_sweep_burst_prints,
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

    /// Evaluate the guarded dual-condition cancel check combining reference jump vs target
    /// half-spread and optional directional sweep surge confirmation.
    #[must_use]
    pub fn should_cancel_guarded(
        &self,
        is_bid: bool,
        prev_ref_mid: f64,
        cur_ref_mid: f64,
        target_half_spread_bps: Option<f64>,
        now_ms: u64,
        sweeps: &DirectionalSweepTracker,
    ) -> bool {
        let mut eff_threshold = self.cfg.adverse_move_bps;
        if self.cfg.require_exceed_target_half_spread
            && let Some(hs) = target_half_spread_bps
            && hs.is_finite()
            && hs > 0.0
        {
            eff_threshold = eff_threshold.max(hs * self.cfg.half_spread_mult);
        }
        if self.adverse_move_bps(is_bid, prev_ref_mid, cur_ref_mid) < eff_threshold {
            return false;
        }
        if !self.cfg.require_sweep_surge {
            return true;
        }
        let (burst_usd, count) = sweeps.burst_stats(now_ms, self.cfg.sweep_burst_window_ms, is_bid);
        burst_usd >= self.cfg.min_sweep_burst_notional_usd
            && count >= self.cfg.min_sweep_burst_prints
    }

    /// Check both `(cancel_bid, cancel_ask)` sides using target BBO half-spread when valid.
    #[must_use]
    pub fn check_guarded_sides(
        &self,
        prev_ref_mid: f64,
        cur_ref_mid: f64,
        target_bid: f64,
        target_ask: f64,
        now_ms: u64,
        sweeps: &DirectionalSweepTracker,
    ) -> (bool, bool) {
        let mid = 0.5 * (target_bid + target_ask);
        let hs = (target_bid > 0.0 && target_ask > target_bid && mid > 0.0)
            .then(|| 0.5 * (target_ask - target_bid) / mid * 1e4);
        (
            self.should_cancel_guarded(true, prev_ref_mid, cur_ref_mid, hs, now_ms, sweeps),
            self.should_cancel_guarded(false, prev_ref_mid, cur_ref_mid, hs, now_ms, sweeps),
        )
    }
}

fn default_concentration_penalty_gain() -> f64 {
    4.0
}

fn default_concentration_min_portfolio_turnover_usd() -> f64 {
    5_000.0
}

fn default_concentration_quote_taper_floor() -> f64 {
    1.0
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
    /// Optional per-arm soft cap on portfolio maker turnover share in `(0, 1]`.
    #[serde(default)]
    pub max_symbol_turnover_share: Option<f64>,
    /// Optional per-arm soft cap on portfolio positive PnL share in `(0, 1]`.
    #[serde(default)]
    pub max_symbol_pnl_share: Option<f64>,
    /// Multiplier mapping excess concentration share into upward dual gradient.
    #[serde(default = "default_concentration_penalty_gain")]
    pub concentration_penalty_gain: f64,
    /// Minimum portfolio turnover (USD) before concentration soft caps engage.
    #[serde(default = "default_concentration_min_portfolio_turnover_usd")]
    pub concentration_min_portfolio_turnover_usd: f64,
    /// Minimum opening quote-size multiplier in `(0, 1]` when an arm exceeds share cap (`1.0` disables tapering).
    #[serde(default = "default_concentration_quote_taper_floor")]
    pub concentration_quote_taper_floor: f64,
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
            concentration_quote_taper_floor: default_concentration_quote_taper_floor(),
        }
    }
}

/// Dual-variable shadow cost controller adjusting quoting width to balance
/// turnover quotas against isolated Track 03 loss burn and cross-arm concentration.
#[derive(Clone, Copy, Debug)]
pub struct LagrangianTurnoverController {
    cfg: LagrangianControllerConfig,
    lambda: f64,
    peak_lambda: f64,
    quote_size_scale: f64,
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
        let taper_floor = if cfg.concentration_quote_taper_floor.is_finite()
            && cfg.concentration_quote_taper_floor > 0.0
            && cfg.concentration_quote_taper_floor <= 1.0
        {
            cfg.concentration_quote_taper_floor
        } else {
            1.0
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
                concentration_quote_taper_floor: taper_floor,
            },
            lambda: 0.0,
            peak_lambda: 0.0,
            quote_size_scale: 1.0,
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

    /// Observe window computing `turnover_share` & `pnl_share` from arm vs portfolio totals.
    pub fn observe_arm_window(
        &mut self,
        rate_per_min: f64,
        realized_loss_usd: f64,
        arm_turnover_usd: f64,
        port_turnover_usd: f64,
        arm_pnl_usd: f64,
        port_pos_pnl_usd: f64,
    ) {
        let t_share = if port_turnover_usd > 0.0 {
            arm_turnover_usd / port_turnover_usd
        } else {
            0.0
        };
        let p_share = if port_pos_pnl_usd > 0.0 {
            arm_pnl_usd.max(0.0) / port_pos_pnl_usd
        } else {
            0.0
        };
        self.observe_window_with_concentration(
            rate_per_min,
            realized_loss_usd,
            t_share,
            p_share,
            port_turnover_usd,
        );
    }

    /// Update dual shadow cost and concentration taper from turnover, loss, and cross-arm share.
    pub fn observe_window_with_concentration(
        &mut self,
        observed_turnover_usd_per_min: f64,
        realized_loss_usd: f64,
        turnover_share: f64,
        pnl_share: f64,
        portfolio_turnover_usd: f64,
    ) {
        if !observed_turnover_usd_per_min.is_finite() || !realized_loss_usd.is_finite() {
            self.lambda = self.cfg.max_lambda;
            self.peak_lambda = self.cfg.max_lambda;
            self.quote_size_scale = self.cfg.concentration_quote_taper_floor;
            return;
        }
        let loss_ratio = (realized_loss_usd.max(0.0) / self.cfg.loss_budget_usd).clamp(0.0, 2.0);
        let turnover_gap = (observed_turnover_usd_per_min - self.cfg.target_turnover_usd_per_min)
            / self.cfg.target_turnover_usd_per_min;
        let mut excess_share = 0.0_f64;
        if portfolio_turnover_usd.is_finite()
            && portfolio_turnover_usd >= self.cfg.concentration_min_portfolio_turnover_usd
        {
            if let Some(cap) = self.cfg.max_symbol_turnover_share
                && turnover_share.is_finite()
            {
                excess_share = excess_share.max((turnover_share - cap).max(0.0));
            }
            if let Some(cap) = self.cfg.max_symbol_pnl_share
                && pnl_share.is_finite()
            {
                excess_share = excess_share.max((pnl_share - cap).max(0.0));
            }
        }
        let conc_grad = self.cfg.concentration_penalty_gain * excess_share;
        let grad = self.cfg.loss_penalty_gain * (loss_ratio - 0.5) + turnover_gap + conc_grad;
        self.lambda = (self.lambda + self.cfg.step_size * grad).clamp(0.0, self.cfg.max_lambda);
        self.peak_lambda = self.peak_lambda.max(self.lambda);
        let floor = self.cfg.concentration_quote_taper_floor.clamp(0.05, 1.0);
        self.quote_size_scale = if excess_share <= 0.0 {
            1.0
        } else {
            let frac = (excess_share / 0.20).clamp(0.0, 1.0);
            (1.0 - frac * (1.0 - floor)).clamp(floor, 1.0)
        };
    }

    /// Current non-negative Lagrangian dual multiplier `lambda`.
    #[must_use]
    pub fn lambda(&self) -> f64 {
        self.lambda
    }

    /// Largest observed dual multiplier since the controller started.
    #[must_use]
    pub fn peak_lambda(&self) -> f64 {
        self.peak_lambda
    }

    /// Current opening quote-size multiplier in `(0, 1]` from cross-arm concentration pacing.
    #[must_use]
    pub fn quote_size_scale(&self) -> f64 {
        self.quote_size_scale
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
                !s.require_sweep_surge || s.sweep_burst_window_ms > 0,
                "arm '{}' lead_cancel_shield.sweep_burst_window_ms must be > 0",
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
            ensure!(
                c.concentration_quote_taper_floor.is_finite()
                    && c.concentration_quote_taper_floor > 0.0
                    && c.concentration_quote_taper_floor <= 1.0,
                "arm '{}' concentration_quote_taper_floor must be in (0, 1]",
                arm.symbol
            );
            ensure!(
                c.concentration_penalty_gain.is_finite() && c.concentration_penalty_gain >= 0.0,
                "arm '{}' concentration_penalty_gain must be >= 0",
                arm.symbol
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
