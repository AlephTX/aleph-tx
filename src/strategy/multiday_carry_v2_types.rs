pub use crate::strategy::multiday_carry::PriorSettlement;
use crate::strategy::multiday_carry::TenHourCarryCheckpoint;
pub use crate::strategy::rwa_calendar::DEFAULT_RWA_FLATTEN_LEAD_MS;
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub(super) const BPS: Decimal = Decimal::from_parts(10_000, 0, 0, false, 0);
pub(super) const UNIT_MS: u64 = 36_000_000;
pub(super) const DAY_MS: u64 = 86_400_000;

/// Locked institutional risk constants (0 strategy DoF).
pub const CARRY_V2_LIQ_BUFFER_TRIGGER: Decimal = Decimal::from_parts(15, 0, 0, false, 2); // 0.15
pub const CARRY_V2_LIQ_BUFFER_TARGET: Decimal = Decimal::from_parts(25, 0, 0, false, 2); // 0.25

fn default_hourly_intervals() -> [u64; 2] {
    [3_600_000, 3_600_000]
}
fn default_settle_no_entry_ms() -> u64 {
    300_000
}
fn default_mmr_pair() -> [Decimal; 2] {
    let v = Decimal::from_parts(5, 0, 0, false, 2);
    [v, v]
}
fn default_max_lev() -> Decimal {
    Decimal::from(3)
}
fn default_persistence_slots() -> usize {
    3
}
fn default_edge_cost_mult() -> Decimal {
    Decimal::from_parts(25, 0, 0, false, 1) // 2.5
}
fn default_true() -> bool {
    true
}
fn default_rwa_lead_ms() -> u64 {
    DEFAULT_RWA_FLATTEN_LEAD_MS
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiDayCarryV2Config {
    pub market: String,
    pub legs: [String; 2],
    pub decision_start_ms: u64,
    pub end_ms: u64,
    /// Must be strictly positive in V2 so post-window settlements cannot leak into prior signal.
    pub min_publication_lag_ms: u64,
    /// Independent UTC funding intervals per leg `[leg0, leg1]` (supports 1h vs 8h async legs).
    #[serde(default = "default_hourly_intervals")]
    pub funding_intervals_ms: [u64; 2],
    #[serde(default)]
    pub funding_offsets_ms: [u64; 2],
    /// No-entry guard window `[slot - w, slot + w]` around either leg's funding settlement.
    #[serde(default = "default_settle_no_entry_ms")]
    pub settle_no_entry_window_ms: u64,
    #[serde(with = "rust_decimal::serde::str")]
    pub capital_usd: Decimal,
    /// Optional per-leg isolated collateral `[cap0, cap1]` (defaults to 50/50 split of `capital_usd`).
    #[serde(default)]
    pub leg_capital_usd: Option<[Decimal; 2]>,
    /// Scalar maintenance margin rate per leg (`0 < mmr < 1`).
    #[serde(default = "default_mmr_pair")]
    pub leg_mmr: [Decimal; 2],
    #[serde(default = "default_max_lev", with = "rust_decimal::serde::str")]
    pub max_single_leg_leverage: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_loss_budget_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub target_leg_notional_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub min_forecast_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub trailing_exit_threshold_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub partner_fee_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub conditional_markout_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub min_entry_profit_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_basis_drawdown_bps: Decimal,
    #[serde(default)]
    pub leg_entry_fee_bps: [Decimal; 2],
    #[serde(default)]
    pub leg_exit_fee_bps: [Decimal; 2],
    /// Two-leg stressed exit spread cost (e.g., WS Cohort 1 `2*P95` exit spread in bps).
    #[serde(default, with = "rust_decimal::serde::str")]
    pub stressed_exit_spread_bps: Decimal,
    #[serde(default, with = "rust_decimal::serde::str")]
    pub fixed_overhead_usd_per_day: Decimal,
    #[serde(default = "default_true")]
    pub exit_on_missing_witness: bool,
    /// Persistence gate (`N` latest causal settlements must confirm direction & edge).
    #[serde(default = "default_persistence_slots")]
    pub persistence_min_consecutive_slots: usize,
    #[serde(default = "default_edge_cost_mult", with = "rust_decimal::serde::str")]
    pub persistence_edge_cost_mult: Decimal,
    /// Optional causal pre-window vol ceiling (`hat_sigma < P80`).
    #[serde(default)]
    pub max_prior_vol_bps: Option<Decimal>,
    #[serde(default)]
    pub target_prior_rate_vol_bps: Option<Decimal>,
    #[serde(default)]
    pub is_rwa: bool,
    #[serde(default = "default_rwa_lead_ms")]
    pub rwa_flatten_lead_ms: u64,
}

impl MultiDayCarryV2Config {
    pub fn resolved_leg_capitals(&self) -> [Decimal; 2] {
        let half = self.capital_usd / Decimal::from(2);
        self.leg_capital_usd.unwrap_or([half, half])
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.market.is_empty()
                && !self.legs[0].is_empty()
                && !self.legs[1].is_empty()
                && self.legs[0] != self.legs[1],
            "carry V2 requires distinct leg venues and market symbol"
        );
        ensure!(
            self.decision_start_ms > 0
                && self.end_ms > self.decision_start_ms
                && self.end_ms - self.decision_start_ms >= UNIT_MS,
            "carry V2 campaign must span at least one continuous 10h unit"
        );
        ensure!(
            self.min_publication_lag_ms > 0,
            "carry V2 requires strictly positive min_publication_lag_ms"
        );
        for leg in 0..2 {
            ensure!(
                self.funding_intervals_ms[leg] > 0
                    && self.funding_offsets_ms[leg] < self.funding_intervals_ms[leg],
                "invalid funding interval or UTC offset on leg {leg}"
            );
            ensure!(
                self.leg_mmr[leg] > Decimal::ZERO && self.leg_mmr[leg] < Decimal::ONE,
                "invalid scalar MMR on leg {leg}"
            );
        }
        let leg_caps = self.resolved_leg_capitals();
        ensure!(
            self.capital_usd > Decimal::ZERO
                && leg_caps[0] > Decimal::ZERO
                && leg_caps[1] > Decimal::ZERO
                && leg_caps[0] + leg_caps[1] <= self.capital_usd
                && self.max_single_leg_leverage > Decimal::ZERO
                && self.max_single_leg_leverage <= Decimal::from(5)
                && self.target_leg_notional_usd > Decimal::ZERO
                && self.target_leg_notional_usd <= leg_caps[0] * self.max_single_leg_leverage
                && self.target_leg_notional_usd <= leg_caps[1] * self.max_single_leg_leverage
                && self.max_loss_budget_usd > Decimal::ZERO
                && self.max_loss_budget_usd <= self.capital_usd
                && self.stressed_exit_spread_bps >= Decimal::ZERO
                && self.max_basis_drawdown_bps > Decimal::ZERO
                && self.min_forecast_bps > Decimal::ZERO
                && self.fixed_overhead_usd_per_day >= Decimal::ZERO,
            "invalid carry V2 capital, leverage, or risk thresholds"
        );
        ensure!(
            (1..=12).contains(&self.persistence_min_consecutive_slots)
                && self.persistence_edge_cost_mult >= Decimal::ZERO
                && self.max_prior_vol_bps.is_none_or(|v| v > Decimal::ZERO)
                && self
                    .target_prior_rate_vol_bps
                    .is_none_or(|v| v > Decimal::ZERO),
            "invalid carry V2 persistence or volatility parameters"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CarryV2Frame {
    pub at_ms: u64,
    #[serde(with = "rust_decimal::serde::str")]
    pub leg0_price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub leg1_price: Decimal,
    /// Independent per-leg witnessed funding rates `[Option<r0>, Option<r1>]` at this timestamp.
    #[serde(default)]
    pub witnessed_leg_rates: [Option<Decimal>; 2],
    #[serde(with = "rust_decimal::serde::str")]
    pub observed_entry_quote_distance_bps: Decimal,
    /// Optional per-leg FX multiplier to account USD (reserved; defaults `[1, 1]`).
    #[serde(default)]
    pub leg_fx_to_usd: Option<[Decimal; 2]>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiDayCarryV2Scenario {
    pub config: MultiDayCarryV2Config,
    pub prior_settlements: Vec<PriorSettlement>,
    pub frames: Vec<CarryV2Frame>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CarryV2ExitReason {
    NoSignal,
    FailedPersistenceGate,
    PriorVolatilityTooHigh,
    BlockedEntryDistance,
    BlockedEntrySettlementWindow,
    RwaPreCloseFlatten,
    MarginDeleveragedToFlat,
    TrailingFundingDecay,
    LossBudgetBreached,
    BasisDrawdownBreached,
    MissingFundingWitness,
    CampaignEnd,
}

#[derive(Debug, Clone, Serialize)]
pub struct MultiDayCarryV2Report {
    pub subtrack: &'static str,
    pub market: String,
    pub legs: [String; 2],
    pub status: &'static str,
    pub frozen_leg0_sign: i32,
    #[serde(with = "rust_decimal::serde::str")]
    pub median_prior_rate_diff_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub pre_window_ten_hour_forecast_bps: Decimal,
    pub persistence_slots_confirmed: usize,
    pub entered: bool,
    pub exit_reason: CarryV2ExitReason,
    #[serde(with = "rust_decimal::serde::str")]
    pub effective_leg_notional_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub base_quantity: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub terminal_open_fraction: Decimal,
    pub deleveraging_events: usize,
    #[serde(with = "rust_decimal::serde::str")]
    pub min_leg_liq_buffer_observed: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub capital_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub price_pnl_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub witnessed_funding_cash_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub fees_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub exit_spread_cost_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub terminal_equity_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub net_variable_pnl_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub fixed_infra_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub net_all_in_pnl_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_drawdown_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub mae_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub mfe_usd: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub end_trade_drawdown_usd: Decimal,
    pub expected_leg_slots: [usize; 2],
    pub witnessed_leg_slots: [usize; 2],
    pub missing_leg_slots: [usize; 2],
    pub funding_witness_complete: bool,
    pub cash_identity_reconciled: bool,
    pub ten_hour_checkpoints: Vec<TenHourCarryCheckpoint>,
}
