//! Configuration, validation, admission outcomes, and portfolio exposure math for Track 03 capacity.

use crate::order_budget::{BatchQuotaMode, OrderBudgetConfig};
use crate::strategy::queue_priority_mm::QuoteSide;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn default_arm_rotation_dwell_ms() -> u64 {
    60_000
}

fn default_arm_rotation_hysteresis_ratio() -> f64 {
    0.15
}

fn default_opportunity_ewma_halflife_ms() -> u64 {
    15_000
}

fn default_opportunity_vol_floor_bps() -> f64 {
    0.25
}

fn default_opportunity_fairness_halflife_ms() -> u64 {
    1_800_000
}

/// Optional capacity, order-budget, and pre-start gating config for Track 03 shadow sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Track03CapacityConfig {
    pub declared_start_ms: Option<u64>,
    pub block_entries_before_declared_start: bool,
    pub order_budget: Option<OrderBudgetConfig>,
    pub batch_quota_mode: BatchQuotaMode,
    pub portfolio_max_gross_notional_usd: Option<f64>,
    #[serde(default)]
    pub portfolio_max_net_notional_usd: Option<f64>,
    /// Admit an entry only if the budget can also absorb its own future cancel plus the exempt
    /// cancels/exits already owed by live resting orders and open positions. Cancels and exits
    /// stay exempt from blocking unless `enforce_hard_429_cooldown_ms` trips on real overflow.
    /// Exact per-transaction bound under `PerTransaction`; one future request under `SingleUnit`.
    #[serde(default = "default_true")]
    pub reserve_cancel_headroom: bool,
    /// When `Some(cooldown_ms)`, rolling-window weight exceeding `max_weight_per_window` triggers a
    /// simulated HTTP 429 cooldown that blocks both new entries and cancels until cooldown expires.
    #[serde(default)]
    pub enforce_hard_429_cooldown_ms: Option<u64>,
    /// Optional hard cap on how many arms may simultaneously place NEW risk-increasing opening
    /// quotes, ranked causally by online `net_spread_bps / sigma_1s_bps`. Cancels, shields, and
    /// reduce-only exits are never blocked. `None` disables the scheduler (default).
    #[serde(default)]
    pub max_active_opening_arms: Option<usize>,
    /// Minimum dwell time (ms) an eligible arm keeps its Top-K opening slot before a stronger
    /// challenger may displace it.
    #[serde(default = "default_arm_rotation_dwell_ms")]
    pub arm_rotation_dwell_ms: u64,
    /// Challenger score must exceed weakest dwell-expired incumbent by this fractional margin.
    #[serde(default = "default_arm_rotation_hysteresis_ratio")]
    pub arm_rotation_hysteresis_ratio: f64,
    /// Exponential half-life (ms) for online spread and realized-variance EWMA.
    #[serde(default = "default_opportunity_ewma_halflife_ms")]
    pub opportunity_ewma_halflife_ms: u64,
    /// Volatility floor (bps / sqrt(s)) in the opportunity score denominator.
    #[serde(default = "default_opportunity_vol_floor_bps")]
    pub opportunity_vol_floor_bps: f64,
    /// When `true`, rotated-out arms also retire existing resting opening quotes (`Keep` -> cancel).
    #[serde(default)]
    pub retire_inactive_opening_quotes: bool,
    /// Causal active-slot time-share fairness dampener gain (`0.0` = disabled). When `> 0`, an
    /// arm whose exponentially smoothed active time share exceeds `min(1, K / N)` has its score
    /// divided by `1 + gain * (share_i - target).max(0)`. Uses only past active time (zero PnL
    /// or future lookahead).
    #[serde(default)]
    pub opportunity_fairness_gain: f64,
    /// Optional per-window cap on `L2CreateOrder` transactions (`places + iocs`), modeling venues
    /// like Lighter Standard that enforce a separate `40 creates/60s` bucket alongside pooled REST.
    #[serde(default)]
    pub max_creates_per_window: Option<u32>,
    /// Optional per-window cap on `L2CancelOrder` transactions (`cancels`), modeling venues
    /// like Lighter Standard that enforce a separate `40 cancels/60s` bucket alongside pooled REST.
    #[serde(default)]
    pub max_cancels_per_window: Option<u32>,
    /// Half-life (ms) of the causal active-slot time-share EWMA (default 30 min).
    #[serde(default = "default_opportunity_fairness_halflife_ms")]
    pub opportunity_fairness_halflife_ms: u64,
}

impl Default for Track03CapacityConfig {
    fn default() -> Self {
        Self {
            declared_start_ms: None,
            block_entries_before_declared_start: false,
            order_budget: None,
            batch_quota_mode: BatchQuotaMode::SingleUnit,
            portfolio_max_gross_notional_usd: None,
            portfolio_max_net_notional_usd: None,
            reserve_cancel_headroom: true,
            enforce_hard_429_cooldown_ms: None,
            max_active_opening_arms: None,
            arm_rotation_dwell_ms: default_arm_rotation_dwell_ms(),
            arm_rotation_hysteresis_ratio: default_arm_rotation_hysteresis_ratio(),
            opportunity_ewma_halflife_ms: default_opportunity_ewma_halflife_ms(),
            opportunity_vol_floor_bps: default_opportunity_vol_floor_bps(),
            retire_inactive_opening_quotes: false,
            opportunity_fairness_gain: 0.0,
            max_creates_per_window: None,
            max_cancels_per_window: None,
            opportunity_fairness_halflife_ms: default_opportunity_fairness_halflife_ms(),
        }
    }
}

/// Validate optional Track 03 capacity and budget limits.
pub fn validate_track03_capacity_config(cfg: &Track03CapacityConfig) -> Result<()> {
    if let Some(budget) = cfg.order_budget {
        budget.validate()?;
    }
    if let Some(cap) = cfg.portfolio_max_gross_notional_usd {
        ensure!(
            cap.is_finite() && cap > 0.0,
            "capacity.portfolio_max_gross_notional_usd must be finite and > 0"
        );
    }
    if let Some(cap) = cfg.portfolio_max_net_notional_usd {
        ensure!(
            cap.is_finite() && cap > 0.0,
            "capacity.portfolio_max_net_notional_usd must be finite and > 0"
        );
    }
    if let Some(cd) = cfg.enforce_hard_429_cooldown_ms {
        ensure!(
            cd > 0,
            "capacity.enforce_hard_429_cooldown_ms must be > 0 when set"
        );
    }
    if let Some(k) = cfg.max_active_opening_arms {
        ensure!(
            k >= 1,
            "capacity.max_active_opening_arms must be >= 1 when set"
        );
    }
    ensure!(
        cfg.arm_rotation_dwell_ms <= 3_600_000,
        "capacity.arm_rotation_dwell_ms must be <= 3_600_000"
    );
    ensure!(
        cfg.arm_rotation_hysteresis_ratio.is_finite()
            && (0.0..=10.0).contains(&cfg.arm_rotation_hysteresis_ratio),
        "capacity.arm_rotation_hysteresis_ratio must be finite and in [0.0, 10.0]"
    );
    ensure!(
        (500..=600_000).contains(&cfg.opportunity_ewma_halflife_ms),
        "capacity.opportunity_ewma_halflife_ms must be in [500, 600_000]"
    );
    ensure!(
        cfg.opportunity_vol_floor_bps.is_finite()
            && cfg.opportunity_vol_floor_bps > 0.0
            && cfg.opportunity_vol_floor_bps <= 50.0,
        "capacity.opportunity_vol_floor_bps must be finite and in (0.0, 50.0]"
    );
    ensure!(
        cfg.opportunity_fairness_gain.is_finite()
            && (0.0..=50.0).contains(&cfg.opportunity_fairness_gain),
        "capacity.opportunity_fairness_gain must be finite and in [0.0, 50.0]"
    );
    if let Some(cap) = cfg.max_creates_per_window {
        ensure!(
            cap > 0,
            "capacity.max_creates_per_window must be > 0 when set"
        );
    }
    if let Some(cap) = cfg.max_cancels_per_window {
        ensure!(
            cap > 0,
            "capacity.max_cancels_per_window must be > 0 when set"
        );
    }
    ensure!(
        (10_000..=14_400_000).contains(&cfg.opportunity_fairness_halflife_ms),
        "capacity.opportunity_fairness_halflife_ms must be in [10_000, 14_400_000]"
    );
    Ok(())
}

/// Admission outcome for a risk-increasing entry quote in Track 03.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track03EntryAdmission {
    Allowed,
    BlockedPreStart,
    BlockedQuota,
    BlockedPortfolioCap,
    BlockedPortfolioNetCap,
}

/// Instantaneous gross and signed worst-case net exposure across Track 03 arms.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Track03PortfolioExposure {
    pub pos_gross_usd: f64,
    pub worst_case_usd: f64,
    pub signed_net_usd: f64,
    pub long_net_wc_usd: f64,
    pub short_net_wc_usd: f64,
}

impl Track03PortfolioExposure {
    /// Fold one arm's position and resting quotes (including `reduce_only` for directional net WC).
    pub fn add_arm(
        &mut self,
        pos_qty: f64,
        mid: f64,
        all_bid_qty: f64,
        all_ask_qty: f64,
        entry_qty: f64,
        has_resting: bool,
    ) {
        if !mid.is_finite() || mid <= 0.0 {
            if pos_qty.abs() > 1e-12 || has_resting {
                self.pos_gross_usd = f64::INFINITY;
                self.worst_case_usd = f64::INFINITY;
                self.long_net_wc_usd = f64::INFINITY;
                self.short_net_wc_usd = f64::INFINITY;
            }
            return;
        }
        let pos_usd = pos_qty * mid;
        self.pos_gross_usd += pos_usd.abs();
        self.worst_case_usd += (pos_qty.abs() + entry_qty) * mid;
        self.signed_net_usd += pos_usd;
        self.long_net_wc_usd += pos_usd + all_bid_qty * mid;
        self.short_net_wc_usd += -pos_usd + all_ask_qty * mid;
    }

    /// Update worst-case counters incrementally when an order is placed (`+1.0`) or removed (`-1.0`).
    pub fn apply_resting_delta(
        &mut self,
        side: QuoteSide,
        notional_usd: f64,
        reduce_only: bool,
        sign: f64,
    ) {
        if !notional_usd.is_finite() || notional_usd <= 0.0 {
            return;
        }
        let delta = sign * notional_usd;
        if !reduce_only {
            self.worst_case_usd = (self.worst_case_usd + delta).max(0.0);
        }
        match side {
            QuoteSide::Bid => self.long_net_wc_usd += delta,
            QuoteSide::Ask => self.short_net_wc_usd += delta,
        }
    }

    /// Return the worst-case net exposure for `side`.
    pub fn side_net(&self, side: QuoteSide) -> f64 {
        match side {
            QuoteSide::Bid => self.long_net_wc_usd,
            QuoteSide::Ask => self.short_net_wc_usd,
        }
    }

    /// Decrement exposure immediately when an order cancels with zero cancel latency.
    pub fn on_cancel(&mut self, delay_ms: u64, side: QuoteSide, qty: f64, mid: f64, ro: bool) {
        if delay_ms == 0 {
            self.apply_resting_delta(side, qty * mid, ro, -1.0);
        }
    }
}
