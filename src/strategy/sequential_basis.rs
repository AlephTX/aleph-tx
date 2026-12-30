//! Dedicated `Entropy (io: HIP-3 0.30/0.90 bps) <-> Lighter Core (Standard 0/0 bps)`
//! sequential basis arbitrage engine (`SequentialBounded`).
//!
//! Safety & architectural invariants:
//! 1. **Static `SequentialBounded` execution**: dispatches the static lagging/thin leg
//!    (`Entropy` `io:` by default, or statically configured `first_leg`) FIRST, waits for
//!    authoritative confirmed fill quantity, and ONLY then quantizes and dispatches the fast
//!    hedge leg (`Lighter` Core `0/0`). Dynamic leg switching is explicitly forbidden in config
//!    validation.
//! 2. **Mandatory 4-leg `roundtrip_fee` gate**: pricing and threshold checks delegate to
//!    [`BasisCoreEngine`] with zero-rebate explicit 4-leg fee accounting (`enforce_roundtrip_fee_gate = true`).
//! 3. **`100 ms` bounded protective unwind + `$500` residual reserve gate**: single-leg orphans
//!    invoke [`crate::strategy::oneleg::evaluate_oneleg_recovery`] within a `100 ms` recovery bound;
//!    new entries are blocked whenever `oms_reserved + unclosed_residual + candidate > $500` (exits,
//!    emergency hedges, and cancels are strictly exempt).
//! 4. **Wave A `MultiBucketOrderBudget` + Wave 2 risk/OMS/journal**: integrates
//!    [`MultiBucketOrderBudget`] (`LighterTxType::CreateOrder` `40/60s`, `CancelOrder` `40/60s`,
//!    `ModifyOrder` `40/60s`, `REST` `60/60s`, optional [`SharedQuotaBacking`]), [`UnifiedOms`],
//!    [`PreTradeRiskPipeline`], [`ExecutionJournalRecord`], session-aware `US_RTH` + Non-RTH bands,
//!    [`CorporateActionGuard`], runtime `growthMode`/`deployerFeeScale` fail-closed policy,
//!    [`DailyLossGuard`], and Perold/Kissell Implementation Shortfall (IS) attribution records.

use crate::daily_loss::DailyLossGuard;
use crate::exchanges::hyperliquid::{PerpAsset as HlPerpAsset, PerpMarket as HlPerpMarket};
use crate::execution::journal::{
    ExecutionJournalRecord, TurnoverPositionAudit, TurnoverSessionContext,
};
use crate::execution::oms::{
    OmsCreateRequest, OmsFill, OmsOrderIdRef, OmsSide, OmsTimeInForce, UnifiedOms,
};
use crate::execution::risk_pipeline::{
    DefensiveMode, ExecutionIntentKind, PreTradeRiskPipeline, RiskCheckInput, RiskVerdict,
};
use crate::execution::types::{
    JournalNs, LatencyTrace, MonotonicNs, SourceNs, VenueId, VenueMarketId,
};
use crate::order_budget::{
    BudgetDecision, BudgetPool, DEFAULT_SHARED_QUOTA_CAPACITY, IpReadBucketGuard,
    LighterStandardBudget, LighterTxType, LinkedLimitWeightPair, MultiBucketOrderBudget,
    OrderBudgetConfig, OrderIntentClass, SharedQuotaBacking, VenueOrderBudget,
};
use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints, BasisMarketContext,
    BasisSessionBandParams, BasisSessionBandsConfig, BasisToxicityGuardConfig,
    FundingSettlementConfig, LatencyBudgetConfig, NormalizedLegBook, ResidualRecoveryPolicy,
    quantize_shared_step_qty, quantize_step_qty, session_regime_at,
};
use crate::strategy::kalman_basis::{KalmanBasisConfig, SessionRegime};
use crate::strategy::oneleg::{
    BasisVenue, OneLegRecoveryConfig, OneLegRecoveryDecision, OneLegRecoveryInput,
    evaluate_oneleg_recovery,
};
use crate::strategy::slow_band::{CorporateActionGuard, SlowBandConfig, SlowBandTracker};
use crate::strategy::tail_risk::{AdlDeltaBreakerConfig, TailRiskConfig};
use crate::strategy::track02_allocator::{
    FundingCarryExitDecision, Track02ExtensionsConfig, cap_paired_clip_notional,
    evaluate_track02_carry_exit_from_clock,
};
use crate::strategy::venue_guards::{
    MultiOraclePolicy, VenueMarketMetadata, VenuePreflightPolicy, validate_venue_market_preflight,
};
use crate::venues::{VenueExecutionCapability, audited_execution_capabilities};
use anyhow::{Context, Result, bail, ensure};
use chrono::NaiveDate;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[path = "sequential_basis_orphan.rs"]
mod orphan;
#[path = "sequential_basis_portfolio.rs"]
mod portfolio_ext;
#[path = "sequential_basis_venues.rs"]
mod route_venues;
use orphan::OrphanAttribution;
pub(crate) use route_venues::{
    PortfolioEntryGateDecision, SequentialEntryGate, SequentialPortfolioEntryCand,
};

/// Venue IDs inside [`UnifiedOms`] matching `src/shm_reader.rs` slot conventions.
pub const VENUE_ID_LIGHTER: VenueId = VenueId::LIGHTER_CORE;
pub const VENUE_ID_ENTROPY: VenueId = VenueId::ENTROPY;

pub const DEFAULT_MAX_WORST_CASE_RESIDUAL_NOTIONAL_USD: f64 = 500.0;
pub const DEFAULT_ORPHAN_UNWIND_MS: u64 = 100;
pub const DEFAULT_ORPHAN_MAX_RECOVERY_WINDOW_MS: i64 = 1_000;
pub const DEFAULT_HL_MIN_ORDER_NOTIONAL_USD: f64 = 10.0;
pub const DEFAULT_LIGHTER_MIN_ORDER_NOTIONAL_USD: f64 = 5.0;

fn default_true() -> bool {
    true
}
fn default_hl_dex() -> String {
    "io".to_owned()
}
fn default_entropy_entry_fee_bps() -> f64 {
    0.90
}
fn default_entropy_exit_fee_bps() -> f64 {
    0.90
}
fn default_entry_bp() -> f64 {
    5.0
}
fn default_max_entry_bp() -> f64 {
    35.0
}
fn default_persist_ms() -> u64 {
    100
}
fn default_ladder_floor_frac() -> f64 {
    0.25
}
fn default_ladder_scale_bps() -> f64 {
    2.0
}
fn default_ladder_convex_power() -> f64 {
    1.0
}
fn default_max_hold_ms() -> u64 {
    7_200_000
}
fn default_max_book_age_ms() -> u64 {
    1_000
}
fn default_max_venue_clock_skew_ms() -> u64 {
    2_000
}
fn default_slippage_bps() -> f64 {
    8.0
}
fn default_take_fraction() -> f64 {
    0.5
}
fn default_max_deployer_fee_scale() -> f64 {
    1.0
}
fn default_max_oracle_divergence_bps() -> f64 {
    25.0
}
fn default_max_oracle_age_ms() -> u64 {
    2_000
}
fn default_poll_interval_ms() -> u64 {
    50
}
fn default_account_refresh_interval_ms() -> u64 {
    1_000
}
fn default_max_worst_case_residual_usd() -> f64 {
    DEFAULT_MAX_WORST_CASE_RESIDUAL_NOTIONAL_USD
}
fn default_bbo_shm_path() -> String {
    "/dev/shm/aleph-matrix".to_owned()
}
fn default_depth_shm_path() -> String {
    "/dev/shm/aleph-depth".to_owned()
}
fn default_entropy_shm_exchange_id() -> u8 {
    9
}
fn default_lighter_shm_exchange_id() -> u8 {
    2
}
fn default_corp_action_poll_interval_ms() -> u64 {
    300_000
}
fn default_corp_action_close_hour_utc() -> u32 {
    20
}
fn default_corp_action_close_minute_utc() -> u32 {
    55
}

/// Static leg selector for `SequentialBounded` execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SequentialLeg {
    #[default]
    Entropy,
    Lighter,
}

impl SequentialLeg {
    #[inline]
    pub const fn other(self) -> Self {
        match self {
            Self::Entropy => Self::Lighter,
            Self::Lighter => Self::Entropy,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Entropy => "entropy",
            Self::Lighter => "lighter",
        }
    }

    #[inline]
    const fn to_oneleg_venue(self) -> BasisVenue {
        match self {
            Self::Entropy => BasisVenue::Hyperliquid,
            Self::Lighter => BasisVenue::Arcus,
        }
    }

    #[inline]
    const fn from_oneleg_venue(v: BasisVenue) -> Self {
        match v {
            BasisVenue::Hyperliquid => Self::Entropy,
            BasisVenue::Arcus => Self::Lighter,
        }
    }
}

/// Execution sequencing mode. Only `SequentialBounded` is valid; `DynamicLegSwitching` is
/// parsed only so config validation rejects it explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SequentialExecutionMode {
    #[default]
    SequentialBounded,
    DynamicLegSwitching,
}

/// Per-session threshold parameters (`US_RTH` vs `Non-RTH`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionBandParams {
    pub entry_bp: f64,
    pub exit_bp: f64,
    pub max_entry_bp: f64,
    pub slippage_bps: f64,
    #[serde(default)]
    pub persist_ms: Option<u64>,
}

impl Default for SessionBandParams {
    fn default() -> Self {
        Self {
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            slippage_bps: 8.0,
            persist_ms: None,
        }
    }
}

impl SessionBandParams {
    pub fn validate(&self, label: &str) -> Result<()> {
        ensure!(
            self.entry_bp.is_finite()
                && self.exit_bp.is_finite()
                && self.max_entry_bp.is_finite()
                && self.entry_bp > 0.0
                && self.max_entry_bp > self.entry_bp,
            "session_bands.{label} requires finite 0 < entry_bp < max_entry_bp"
        );
        ensure!(
            self.slippage_bps.is_finite() && self.slippage_bps > 0.0 && self.slippage_bps <= 100.0,
            "session_bands.{label}.slippage_bps must be in (0, 100]"
        );
        Ok(())
    }
}

/// Session-aware entry/exit band hurdles covering `US_RTH` and Non-RTH.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionBandsConfig {
    pub enabled: bool,
    pub us_rth: SessionBandParams,
    pub non_rth: SessionBandParams,
}

impl Default for SessionBandsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            us_rth: SessionBandParams {
                entry_bp: 5.0,
                exit_bp: 0.0,
                max_entry_bp: 30.0,
                slippage_bps: 8.0,
                persist_ms: None,
            },
            non_rth: SessionBandParams {
                entry_bp: 8.0,
                exit_bp: 0.5,
                max_entry_bp: 40.0,
                slippage_bps: 10.0,
                persist_ms: None,
            },
        }
    }
}

impl SessionBandsConfig {
    pub fn validate(&self) -> Result<()> {
        self.us_rth.validate("us_rth")?;
        self.non_rth.validate("non_rth")?;
        Ok(())
    }

    #[inline]
    pub fn active_band(&self, regime: SessionRegime) -> SessionBandParams {
        match regime {
            SessionRegime::UsRth => self.us_rth,
            SessionRegime::PreMarket | SessionRegime::PostMarket | SessionRegime::OffHours => {
                self.non_rth
            }
        }
    }
}

/// `100 ms` bounded protective orphan unwind configuration delegating to [`evaluate_oneleg_recovery`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SequentialOrphanUnwindConfig {
    pub enabled: bool,
    /// Reaction delay before initiating protective unwind (`ms`, default `100`).
    pub unwind_delay_ms: u64,
    /// Maximum recovery window before forcing flatten (`ms`, default `100`).
    pub max_recovery_window_ms: i64,
    /// Max net recovery loss in bps when completing a bounded hedge.
    pub max_recovery_loss_bps: f64,
    /// Adverse move on the filled leg's venue (bps) triggering immediate flatten/abort.
    pub first_leg_adverse_abort_bps: f64,
    /// Extra slippage cushion (bps) for protective reduce-only flatten IOC.
    pub flatten_slippage_bps: f64,
    /// Maximum protective unwind retry count before escalating to HaltAndFlatten.
    pub max_retries: u32,
}

impl Default for SequentialOrphanUnwindConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            unwind_delay_ms: DEFAULT_ORPHAN_UNWIND_MS,
            max_recovery_window_ms: DEFAULT_ORPHAN_MAX_RECOVERY_WINDOW_MS,
            max_recovery_loss_bps: 3.0,
            first_leg_adverse_abort_bps: 8.0,
            flatten_slippage_bps: 15.0,
            max_retries: 3,
        }
    }
}

impl SequentialOrphanUnwindConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.enabled,
            "orphan_unwind.enabled must be true for bounded single-leg protection"
        );
        ensure!(
            (1..=5_000).contains(&self.unwind_delay_ms),
            "orphan_unwind.unwind_delay_ms must be in 1..=5000"
        );
        ensure!(
            (1..=5_000).contains(&self.max_recovery_window_ms),
            "orphan_unwind.max_recovery_window_ms must be in 1..=5000"
        );
        ensure!(
            self.max_recovery_window_ms > self.unwind_delay_ms as i64,
            "orphan_unwind.max_recovery_window_ms must exceed unwind_delay_ms"
        );
        ensure!(
            self.max_recovery_loss_bps.is_finite()
                && self.max_recovery_loss_bps >= 0.0
                && self.max_recovery_loss_bps <= 100.0,
            "orphan_unwind.max_recovery_loss_bps must be in [0, 100]"
        );
        ensure!(
            self.first_leg_adverse_abort_bps.is_finite()
                && self.first_leg_adverse_abort_bps > 0.0
                && self.first_leg_adverse_abort_bps <= 200.0,
            "orphan_unwind.first_leg_adverse_abort_bps must be in (0, 200]"
        );
        ensure!(
            self.flatten_slippage_bps.is_finite()
                && self.flatten_slippage_bps > 0.0
                && self.flatten_slippage_bps <= 200.0,
            "orphan_unwind.flatten_slippage_bps must be in (0, 200]"
        );
        ensure!(
            self.max_retries > 0,
            "orphan_unwind.max_retries must be > 0"
        );
        Ok(())
    }

    pub fn to_oneleg_config(&self) -> OneLegRecoveryConfig {
        OneLegRecoveryConfig {
            max_recovery_loss_bps: self.max_recovery_loss_bps,
            first_leg_adverse_abort_bps: self.first_leg_adverse_abort_bps,
            flatten_slippage_bps: self.flatten_slippage_bps,
            max_recovery_window_ms: self.max_recovery_window_ms,
            ..Default::default()
        }
    }
}

/// Lighter Core Standard (`40 Create/Cancel/Modify per 60s` + `60 REST/60s`) budget config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LighterBudgetConfig {
    pub soft_entry_cap_rest: u32,
    pub tx_type_soft_entry_cap: u32,
    pub cooldown_ms_on_rate_limit: u64,
    pub max_consecutive_rate_limits_before_halt: u32,
    /// Optional directory for cross-process [`SharedQuotaBacking`] ledgers (`rest`, `create`, `cancel`, `modify`).
    pub shared_quota_dir: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub enforced: bool,
}

impl Default for LighterBudgetConfig {
    fn default() -> Self {
        Self {
            soft_entry_cap_rest: 45,
            tx_type_soft_entry_cap: 28,
            cooldown_ms_on_rate_limit: LighterStandardBudget::MIN_COOLDOWN_MS,
            max_consecutive_rate_limits_before_halt: 3,
            shared_quota_dir: None,
            enforced: true,
        }
    }
}

impl LighterBudgetConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=LighterStandardBudget::REST_HARD_CAP_PER_MIN).contains(&self.soft_entry_cap_rest),
            "lighter_budget.soft_entry_cap_rest must be in 1..={}",
            LighterStandardBudget::REST_HARD_CAP_PER_MIN
        );
        ensure!(
            (1..=LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN)
                .contains(&self.tx_type_soft_entry_cap),
            "lighter_budget.tx_type_soft_entry_cap must be in 1..={}",
            LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN
        );
        ensure!(
            self.cooldown_ms_on_rate_limit >= LighterStandardBudget::MIN_COOLDOWN_MS,
            "lighter_budget.cooldown_ms_on_rate_limit must be >= {}ms",
            LighterStandardBudget::MIN_COOLDOWN_MS
        );
        ensure!(
            self.max_consecutive_rate_limits_before_halt > 0,
            "lighter_budget.max_consecutive_rate_limits_before_halt must be > 0"
        );
        Ok(())
    }
}

/// Entropy (`io:` Hyperliquid HIP-3) sliding order budget + IP token bucket config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EntropyBudgetConfig {
    pub order_budget: OrderBudgetConfig,
    pub ip_bucket_capacity: u32,
    pub ip_bucket_refill_per_sec: u32,
    pub ip_cooldown_ms: u64,
    pub ip_max_consecutive_rate_limits: u32,
    pub shared_quota_path: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub enforced: bool,
}

impl Default for EntropyBudgetConfig {
    fn default() -> Self {
        Self {
            order_budget: OrderBudgetConfig::default(),
            ip_bucket_capacity: 1_200,
            ip_bucket_refill_per_sec: 20,
            ip_cooldown_ms: 10_000,
            ip_max_consecutive_rate_limits: 5,
            shared_quota_path: None,
            enforced: true,
        }
    }
}

impl EntropyBudgetConfig {
    pub fn validate(&self) -> Result<()> {
        self.order_budget.validate()?;
        ensure!(
            self.ip_bucket_capacity > 0 && self.ip_bucket_refill_per_sec > 0,
            "entropy_budget IP bucket capacity and refill_per_sec must be > 0"
        );
        ensure!(
            self.ip_cooldown_ms > 0 && self.ip_max_consecutive_rate_limits > 0,
            "entropy_budget IP cooldown and halt threshold must be > 0"
        );
        Ok(())
    }
}

/// Optional SHM BBO/Depth feed settings (default `enabled = false`, slots 9 = Entropy, 2 = Lighter).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShmBookFeedConfig {
    pub enabled: bool,
    #[serde(default = "default_bbo_shm_path")]
    pub bbo_shm_path: String,
    #[serde(default = "default_depth_shm_path")]
    pub depth_shm_path: String,
    pub symbol_id: usize,
    #[serde(default = "default_entropy_shm_exchange_id")]
    pub entropy_exchange_id: u8,
    #[serde(default = "default_lighter_shm_exchange_id")]
    pub lighter_exchange_id: u8,
}

impl Default for ShmBookFeedConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bbo_shm_path: default_bbo_shm_path(),
            depth_shm_path: default_depth_shm_path(),
            symbol_id: 0,
            entropy_exchange_id: default_entropy_shm_exchange_id(),
            lighter_exchange_id: default_lighter_shm_exchange_id(),
        }
    }
}

impl ShmBookFeedConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.symbol_id < NUM_SYMBOLS,
            "shm_book_feed.symbol_id ({}) must be < {NUM_SYMBOLS}",
            self.symbol_id
        );
        ensure!(
            usize::from(self.entropy_exchange_id) < NUM_EXCHANGES
                && usize::from(self.lighter_exchange_id) < NUM_EXCHANGES
                && self.entropy_exchange_id != self.lighter_exchange_id,
            "shm_book_feed exchange IDs must be distinct and < {NUM_EXCHANGES}"
        );
        if self.enabled {
            ensure!(
                !self.bbo_shm_path.trim().is_empty() && !self.depth_shm_path.trim().is_empty(),
                "shm_book_feed paths must be non-empty when enabled"
            );
        }
        Ok(())
    }
}

/// Corporate action / split schedule guard configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CorporateActionMonitorConfig {
    pub enabled: bool,
    #[serde(default = "default_corp_action_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_corp_action_close_hour_utc")]
    pub close_hour_utc: u32,
    #[serde(default = "default_corp_action_close_minute_utc")]
    pub close_minute_utc: u32,
    pub scheduled_ex_date: Option<String>,
    pub scheduled_announced_at_ms: Option<i64>,
    pub fail_closed_on_fetch_error: bool,
}

impl Default for CorporateActionMonitorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_interval_ms: default_corp_action_poll_interval_ms(),
            close_hour_utc: default_corp_action_close_hour_utc(),
            close_minute_utc: default_corp_action_close_minute_utc(),
            scheduled_ex_date: None,
            scheduled_announced_at_ms: None,
            fail_closed_on_fetch_error: true,
        }
    }
}

impl CorporateActionMonitorConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.poll_interval_ms >= 1_000,
            "corporate_actions.poll_interval_ms must be >= 1000"
        );
        ensure!(
            self.close_hour_utc < 24 && self.close_minute_utc < 60,
            "corporate_actions close UTC time {:02}:{:02} is invalid",
            self.close_hour_utc,
            self.close_minute_utc
        );
        if let Some(ref ex_date) = self.scheduled_ex_date {
            NaiveDate::parse_from_str(ex_date.trim(), "%Y-%m-%d").with_context(|| {
                format!("corporate_actions.scheduled_ex_date {ex_date:?} must be YYYY-MM-DD")
            })?;
        }
        Ok(())
    }

    pub fn build_static_guard(&self, symbol: &str) -> Option<CorporateActionGuard> {
        if !self.enabled {
            return None;
        }
        let raw_date = self.scheduled_ex_date.as_deref()?.trim();
        let ex_date = NaiveDate::parse_from_str(raw_date, "%Y-%m-%d").ok()?;
        let announced_at_ms = self.scheduled_announced_at_ms.unwrap_or(0);
        CorporateActionGuard::split_for_ex_date(
            symbol,
            announced_at_ms,
            ex_date,
            self.close_hour_utc,
            self.close_minute_utc,
        )
    }
}

/// Cross-process portfolio gross notional cap config (`SharedPortfolioGrossLedger`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SharedPortfolioCapConfig {
    pub ledger_path: Option<PathBuf>,
    pub max_gross_notional_usd: Option<f64>,
}

impl SharedPortfolioCapConfig {
    pub fn validate(&self) -> Result<()> {
        match (&self.ledger_path, self.max_gross_notional_usd) {
            (None, None) => Ok(()),
            (Some(path), Some(cap)) => {
                ensure!(
                    !path.as_os_str().is_empty(),
                    "portfolio_cap.ledger_path must be non-empty when set"
                );
                ensure!(
                    cap.is_finite() && cap > 0.0,
                    "portfolio_cap.max_gross_notional_usd must be finite and > 0"
                );
                Ok(())
            }
            _ => bail!(
                "portfolio_cap.ledger_path and portfolio_cap.max_gross_notional_usd must either both be set or both be omitted"
            ),
        }
    }
}

/// Complete validated configuration for the `entropy_x_lighter` `SequentialBounded` basis engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EntropyLighterConfig {
    pub network: String,
    #[serde(default = "default_hl_dex")]
    pub hl_dex: String,
    pub hl_coin: String,
    pub lighter_market_id: i64,
    pub lighter_symbol: String,
    #[serde(default)]
    pub lighter_static_precision:
        Option<crate::exchanges::lighter::rest_guard::LighterMarketPrecision>,
    #[serde(default = "default_true")]
    pub ws_first_execution: bool,

    pub execution_mode: SequentialExecutionMode,
    pub first_leg: SequentialLeg,
    pub dynamic_leg_switching: bool,

    #[serde(default = "default_true")]
    pub enforce_roundtrip_fee_gate: bool,
    #[serde(default = "default_entropy_entry_fee_bps")]
    pub entropy_entry_fee_bps: f64,
    #[serde(default = "default_entropy_exit_fee_bps")]
    pub entropy_exit_fee_bps: f64,
    pub lighter_entry_fee_bps: f64,
    pub lighter_exit_fee_bps: f64,
    /// Entropy maker fee for resting ALO Leg 1 fills; `None` keeps the entry/exit taker rates.
    #[serde(default)]
    pub entropy_maker_fee_bps: Option<f64>,
    pub fee_rebate_bps: f64,

    #[serde(default = "default_entry_bp")]
    pub entry_bp: f64,
    pub exit_bp: f64,
    #[serde(default = "default_max_entry_bp")]
    pub max_entry_bp: f64,
    #[serde(default = "default_persist_ms")]
    pub persist_ms: u64,
    #[serde(default = "default_true")]
    pub post_trade_refresh_lock: bool,

    pub clip_usd: f64,
    pub max_notional_usd: f64,
    pub canary_max_order_usd: f64,
    pub canary_max_total_notional_usd: f64,
    #[serde(default = "default_max_worst_case_residual_usd")]
    pub max_worst_case_residual_notional_usd: f64,

    pub allocated_capital_usd: f64,
    pub daily_loss_limit_pct: f64,

    #[serde(default = "default_ladder_floor_frac")]
    pub ladder_floor_frac: f64,
    #[serde(default = "default_ladder_scale_bps")]
    pub ladder_scale_bps: f64,
    #[serde(default = "default_ladder_convex_power")]
    pub ladder_convex_power: f64,

    #[serde(default = "default_max_hold_ms")]
    pub max_hold_ms: u64,
    #[serde(default = "default_max_book_age_ms")]
    pub max_entropy_book_age_ms: u64,
    #[serde(default = "default_max_book_age_ms")]
    pub max_lighter_book_age_ms: u64,
    #[serde(default = "default_max_venue_clock_skew_ms")]
    pub max_venue_clock_skew_ms: u64,
    #[serde(default = "default_slippage_bps")]
    pub slippage_bps: f64,
    #[serde(default = "default_take_fraction")]
    pub take_fraction: f64,

    #[serde(default = "default_true")]
    pub require_hl_growth_mode: bool,
    #[serde(default = "default_max_deployer_fee_scale")]
    pub max_hl_deployer_fee_scale: f64,
    #[serde(default = "default_true")]
    pub require_isolated_lighter_address: bool,
    #[serde(default = "default_max_oracle_divergence_bps")]
    pub max_oracle_divergence_bps: f64,
    #[serde(default = "default_max_oracle_age_ms")]
    pub max_oracle_age_ms: u64,
    #[serde(default = "default_true")]
    pub require_reference_oracle_for_entry: bool,

    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_account_refresh_interval_ms")]
    pub account_refresh_interval_ms: u64,

    #[serde(default = "default_true")]
    pub dry_run: bool,
    pub live_enabled: bool,

    pub journal_path: PathBuf,
    pub daily_loss_state_path: PathBuf,
    pub is_telemetry_path: Option<PathBuf>,
    #[serde(default)]
    pub kill_switch_path: Option<PathBuf>,
    #[serde(default)]
    pub nonce_high_water_dir: Option<PathBuf>,
    #[serde(default)]
    pub portfolio_cap: SharedPortfolioCapConfig,

    pub session_bands: SessionBandsConfig,
    pub orphan_unwind: SequentialOrphanUnwindConfig,
    pub lighter_budget: LighterBudgetConfig,
    pub entropy_budget: EntropyBudgetConfig,
    pub tail_risk: TailRiskConfig,
    pub adl_delta_breaker: AdlDeltaBreakerConfig,
    pub residual_policy: ResidualRecoveryPolicy,
    pub kalman_basis: Option<KalmanBasisConfig>,
    pub funding_settlement: FundingSettlementConfig,
    pub multi_oracle: Option<MultiOraclePolicy>,
    pub latency_budget: LatencyBudgetConfig,
    pub spread_cost_entry_coeff: f64,
    pub slow_band_enabled: bool,
    pub slow_band: SlowBandConfig,
    pub shm_book_feed: ShmBookFeedConfig,
    pub corporate_actions: CorporateActionMonitorConfig,
    #[serde(default)]
    pub toxicity_guard: BasisToxicityGuardConfig,
    #[serde(default)]
    pub track02_extensions: Option<Track02ExtensionsConfig>,
}

impl Default for EntropyLighterConfig {
    fn default() -> Self {
        Self {
            network: "mainnet".to_owned(),
            hl_dex: default_hl_dex(),
            hl_coin: "io:NVDA".to_owned(),
            lighter_market_id: 0,
            lighter_symbol: "NVDA".to_owned(),
            lighter_static_precision: None,
            ws_first_execution: true,
            execution_mode: SequentialExecutionMode::SequentialBounded,
            first_leg: SequentialLeg::Entropy,
            dynamic_leg_switching: false,
            enforce_roundtrip_fee_gate: true,
            entropy_entry_fee_bps: default_entropy_entry_fee_bps(),
            entropy_exit_fee_bps: default_entropy_exit_fee_bps(),
            lighter_entry_fee_bps: 0.0,
            lighter_exit_fee_bps: 0.0,
            entropy_maker_fee_bps: None,
            fee_rebate_bps: 0.0,
            entry_bp: default_entry_bp(),
            exit_bp: 0.0,
            max_entry_bp: default_max_entry_bp(),
            persist_ms: default_persist_ms(),
            post_trade_refresh_lock: true,
            clip_usd: 50.0,
            max_notional_usd: 100.0,
            canary_max_order_usd: 50.0,
            canary_max_total_notional_usd: 100.0,
            max_worst_case_residual_notional_usd: default_max_worst_case_residual_usd(),
            allocated_capital_usd: 500.0,
            daily_loss_limit_pct: 0.05,
            ladder_floor_frac: default_ladder_floor_frac(),
            ladder_scale_bps: default_ladder_scale_bps(),
            ladder_convex_power: default_ladder_convex_power(),
            max_hold_ms: default_max_hold_ms(),
            max_entropy_book_age_ms: default_max_book_age_ms(),
            max_lighter_book_age_ms: default_max_book_age_ms(),
            max_venue_clock_skew_ms: default_max_venue_clock_skew_ms(),
            slippage_bps: default_slippage_bps(),
            take_fraction: default_take_fraction(),
            require_hl_growth_mode: true,
            max_hl_deployer_fee_scale: default_max_deployer_fee_scale(),
            require_isolated_lighter_address: true,
            max_oracle_divergence_bps: default_max_oracle_divergence_bps(),
            max_oracle_age_ms: default_max_oracle_age_ms(),
            require_reference_oracle_for_entry: true,
            poll_interval_ms: default_poll_interval_ms(),
            account_refresh_interval_ms: default_account_refresh_interval_ms(),
            dry_run: true,
            live_enabled: false,
            journal_path: PathBuf::from("state/entropy_lighter_basis_journal.ndjson"),
            daily_loss_state_path: PathBuf::from("state/entropy_lighter_basis_daily_loss.json"),
            is_telemetry_path: Some(PathBuf::from("state/entropy_lighter_basis_is.ndjson")),
            kill_switch_path: None,
            nonce_high_water_dir: None,
            portfolio_cap: SharedPortfolioCapConfig::default(),
            session_bands: SessionBandsConfig::default(),
            orphan_unwind: SequentialOrphanUnwindConfig::default(),
            lighter_budget: LighterBudgetConfig::default(),
            entropy_budget: EntropyBudgetConfig::default(),
            tail_risk: TailRiskConfig::default(),
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            kalman_basis: None,
            funding_settlement: FundingSettlementConfig::default(),
            multi_oracle: None,
            latency_budget: LatencyBudgetConfig::default(),
            spread_cost_entry_coeff: 0.0,
            slow_band_enabled: false,
            slow_band: SlowBandConfig::default(),
            shm_book_feed: ShmBookFeedConfig::default(),
            corporate_actions: CorporateActionMonitorConfig::default(),
            toxicity_guard: BasisToxicityGuardConfig::default(),
            track02_extensions: None,
        }
    }
}

impl EntropyLighterConfig {
    #[inline]
    pub fn total_roundtrip_fee_bps(&self) -> f64 {
        self.entropy_entry_fee_bps
            + self.entropy_exit_fee_bps
            + self.lighter_entry_fee_bps
            + self.lighter_exit_fee_bps
    }

    pub fn to_basis_core_config(&self) -> BasisCoreConfig {
        let primary_venue_id = self
            .primary_venue()
            .map(|(_, name)| name)
            .unwrap_or("entropy")
            .to_owned();
        BasisCoreConfig {
            primary_venue_id,
            hedge_venue_id: "lighter".to_owned(),
            entry_bp: self.entry_bp,
            exit_bp: self.exit_bp,
            max_entry_bp: self.max_entry_bp,
            persist_ms: self.persist_ms,
            post_trade_refresh_lock: self.post_trade_refresh_lock,
            clip_usd: self.clip_usd,
            max_notional_usd: self.max_notional_usd,
            max_order_usd: self.canary_max_order_usd,
            max_total_notional_usd: self.canary_max_total_notional_usd,
            ladder_floor_frac: self.ladder_floor_frac,
            ladder_scale_bps: self.ladder_scale_bps,
            ladder_convex_power: self.ladder_convex_power,
            max_hold_ms: self.max_hold_ms,
            max_primary_book_age_ms: self.max_entropy_book_age_ms,
            max_hedge_book_age_ms: self.max_lighter_book_age_ms,
            max_venue_clock_skew_ms: self.max_venue_clock_skew_ms,
            slippage_bps: self.slippage_bps,
            max_oracle_divergence_bps: self.max_oracle_divergence_bps,
            require_reference_oracle_for_entry: self.require_reference_oracle_for_entry,
            residual_policy: self.residual_policy,
            adl_delta_breaker: self.adl_delta_breaker,
            kalman_basis: self.kalman_basis,
            funding_settlement: self.funding_settlement,
            multi_oracle: self.multi_oracle,
            latency_budget: self.latency_budget,
            spread_cost_entry_coeff: self.spread_cost_entry_coeff,
            primary_entry_fee_bps: self.entropy_entry_fee_bps,
            primary_exit_fee_bps: self.entropy_exit_fee_bps,
            hedge_entry_fee_bps: self.lighter_entry_fee_bps,
            hedge_exit_fee_bps: self.lighter_exit_fee_bps,
            fee_rebate_bps: self.fee_rebate_bps,
            take_fraction: self.take_fraction,
            session_bands: Some(BasisSessionBandsConfig {
                enabled: self.session_bands.enabled,
                us_rth: BasisSessionBandParams {
                    entry_bp: self.session_bands.us_rth.entry_bp,
                    exit_bp: self.session_bands.us_rth.exit_bp,
                    max_entry_bp: self.session_bands.us_rth.max_entry_bp,
                    slippage_bps: self.session_bands.us_rth.slippage_bps,
                    persist_ms: self.session_bands.us_rth.persist_ms,
                },
                non_rth: BasisSessionBandParams {
                    entry_bp: self.session_bands.non_rth.entry_bp,
                    exit_bp: self.session_bands.non_rth.exit_bp,
                    max_entry_bp: self.session_bands.non_rth.max_entry_bp,
                    slippage_bps: self.session_bands.non_rth.slippage_bps,
                    persist_ms: self.session_bands.non_rth.persist_ms,
                },
            }),
            toxicity_guard: self.toxicity_guard,
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_with_min_order_notional(DEFAULT_HL_MIN_ORDER_NOTIONAL_USD)
    }

    pub(crate) fn validate_with_min_order_notional(
        &self,
        min_order_notional_usd: f64,
    ) -> Result<()> {
        ensure!(
            matches!(self.network.as_str(), "mainnet" | "testnet"),
            "network must be mainnet or testnet"
        );
        let (primary, _) = self.primary_venue()?;
        let valid = |b: u8| b.is_ascii_alphanumeric() || b"-_".contains(&b);
        let coin_ok = if primary == VenueId::ARCUS {
            !self.hl_coin.trim().is_empty() && self.hl_coin.bytes().all(valid)
        } else {
            self.hl_coin
                .strip_prefix(&self.hl_dex)
                .is_some_and(|r| r.starts_with(':') && r.len() > 1)
        };
        let s = &self.shm_book_feed;
        ensure!(
            coin_ok
                && (!s.enabled
                    || (s.entropy_exchange_id, s.lighter_exchange_id)
                        == (primary.0, VenueId::LIGHTER_CORE.0)),
            "invalid coin/shm"
        );
        ensure!(
            crate::exchanges::lighter::valid_market_id(self.lighter_market_id),
            "invalid lighter_market_id {}",
            self.lighter_market_id
        );
        ensure!(
            !self.lighter_symbol.trim().is_empty(),
            "lighter_symbol must be non-empty"
        );
        if let Some(ref prec) = self.lighter_static_precision {
            prec.validate(Some(&self.lighter_symbol))?;
        }

        // Explicit rejection of dynamic leg switching.
        ensure!(
            self.execution_mode == SequentialExecutionMode::SequentialBounded
                && !self.dynamic_leg_switching,
            "dynamic leg switching is forbidden; execution_mode must be sequential_bounded with dynamic_leg_switching = false"
        );

        // Mandatory 4-leg roundtrip_fee gate.
        ensure!(
            self.enforce_roundtrip_fee_gate,
            "enforce_roundtrip_fee_gate is mandatory and cannot be disabled"
        );
        ensure!(
            self.entropy_entry_fee_bps.is_finite()
                && self.entropy_exit_fee_bps.is_finite()
                && self.lighter_entry_fee_bps.is_finite()
                && self.lighter_exit_fee_bps.is_finite()
                && self.entropy_entry_fee_bps >= 0.0
                && self.entropy_exit_fee_bps >= 0.0
                && self.lighter_entry_fee_bps >= 0.0
                && self.lighter_exit_fee_bps >= 0.0,
            "4-leg fee rates must be finite and >= 0"
        );
        ensure!(
            self.entropy_maker_fee_bps
                .is_none_or(|f| f.is_finite() && f >= 0.0),
            "entropy_maker_fee_bps must be finite and >= 0"
        );
        ensure!(
            self.track02_extensions.is_none_or(|e| e
                .valid_passive_leg1(self.first_leg == SequentialLeg::Entropy, self.max_hold_ms)),
            "passive Leg 1 requires the primary venue first, a wait within max_hold_ms, and an optional finite edge floor only when active"
        );
        ensure!(
            self.fee_rebate_bps.is_finite() && self.fee_rebate_bps.abs() <= f64::EPSILON,
            "fee_rebate_bps must be 0.0 under zero-rebate accounting"
        );

        ensure!(
            self.clip_usd.is_finite()
                && self.max_notional_usd.is_finite()
                && self.clip_usd >= min_order_notional_usd
                && self.max_notional_usd >= self.clip_usd,
            "require {min_order_notional_usd:.2} <= clip_usd <= max_notional_usd"
        );
        ensure!(
            self.canary_max_order_usd.is_finite()
                && self.canary_max_total_notional_usd.is_finite()
                && self.canary_max_order_usd >= min_order_notional_usd
                && self.canary_max_total_notional_usd >= self.canary_max_order_usd,
            "invalid canary order/notional caps"
        );
        ensure!(
            self.max_worst_case_residual_notional_usd.is_finite()
                && self.max_worst_case_residual_notional_usd > 0.0
                && self.max_worst_case_residual_notional_usd <= 5_000.0,
            "max_worst_case_residual_notional_usd must be finite and in (0, 5000]"
        );
        ensure!(
            self.allocated_capital_usd.is_finite()
                && self.allocated_capital_usd > 0.0
                && self.daily_loss_limit_pct.is_finite()
                && self.daily_loss_limit_pct > 0.0
                && self.daily_loss_limit_pct < 1.0,
            "invalid allocated_capital_usd or daily_loss_limit_pct"
        );
        ensure!(
            self.poll_interval_ms >= 20
                && self.account_refresh_interval_ms >= self.poll_interval_ms
                && self.max_oracle_age_ms >= self.poll_interval_ms,
            "invalid polling or oracle age intervals"
        );
        ensure!(
            self.max_hl_deployer_fee_scale.is_finite() && self.max_hl_deployer_fee_scale >= 0.0,
            "max_hl_deployer_fee_scale must be finite and >= 0"
        );
        ensure!(
            !self.journal_path.as_os_str().is_empty()
                && !self.daily_loss_state_path.as_os_str().is_empty(),
            "journal_path and daily_loss_state_path must be non-empty"
        );
        if let Some(ref p) = self.kill_switch_path {
            ensure!(
                !p.as_os_str().is_empty(),
                "kill_switch_path must be non-empty when set"
            );
        }

        self.session_bands.validate()?;
        self.orphan_unwind.validate()?;
        self.lighter_budget.validate()?;
        self.entropy_budget.validate()?;
        self.tail_risk.validate()?;
        self.adl_delta_breaker.validate()?;
        self.shm_book_feed.validate()?;
        self.corporate_actions.validate()?;
        self.toxicity_guard.validate()?;
        self.portfolio_cap.validate()?;
        self.to_basis_core_config().validate()?;
        Ok(())
    }

    /// Strict fail-closed live canary gate (`HOLD` unless all caps, guards, and flags pass).
    pub fn validate_canary_live(&self) -> Result<()> {
        self.validate()?;
        ensure!(
            !self.dry_run && self.live_enabled,
            "refusing live canary: requires dry_run = false AND live_enabled = true"
        );
        ensure!(
            self.kill_switch_path
                .as_ref()
                .is_some_and(|p| !p.as_os_str().is_empty()),
            "refusing live canary: kill_switch_path must be configured"
        );
        ensure!(
            self.lighter_budget
                .shared_quota_dir
                .as_ref()
                .is_some_and(|p| !p.as_os_str().is_empty()),
            "refusing live canary: lighter_budget.shared_quota_dir must be configured to enforce shared L1 40/40/60s limits"
        );
        if let Some(cap) = self.portfolio_cap.max_gross_notional_usd {
            ensure!(
                2.0 * self.max_notional_usd <= cap + 1e-6,
                "per-symbol gross max (2 * max_notional_usd = ${:.2}) exceeds portfolio_cap.max_gross_notional_usd (${:.2})",
                2.0 * self.max_notional_usd,
                cap
            );
        }
        ensure!(
            self.clip_usd <= self.canary_max_order_usd,
            "clip_usd (${:.2}) exceeds canary_max_order_usd (${:.2})",
            self.clip_usd,
            self.canary_max_order_usd
        );
        ensure!(
            self.max_notional_usd <= self.canary_max_total_notional_usd,
            "max_notional_usd (${:.2}) exceeds canary_max_total_notional_usd (${:.2})",
            self.max_notional_usd,
            self.canary_max_total_notional_usd
        );
        Ok(())
    }
}

/// Lot, tick, and notional constraints for `Entropy` (`io:`) + `Lighter` Core.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SequentialLegConstraints {
    pub entropy_sz_decimals: u32,
    pub entropy_min_order_notional_usd: f64,
    pub lighter_size_decimals: u8,
    pub lighter_price_decimals: u8,
    pub lighter_min_order_notional_usd: f64,
}

impl Default for SequentialLegConstraints {
    fn default() -> Self {
        Self {
            entropy_sz_decimals: 2,
            entropy_min_order_notional_usd: DEFAULT_HL_MIN_ORDER_NOTIONAL_USD,
            lighter_size_decimals: 2,
            lighter_price_decimals: 2,
            lighter_min_order_notional_usd: DEFAULT_LIGHTER_MIN_ORDER_NOTIONAL_USD,
        }
    }
}

impl SequentialLegConstraints {
    pub fn from_markets(
        hl_asset: &HlPerpAsset,
        lighter_size_decimals: u8,
        lighter_price_decimals: u8,
    ) -> Result<Self> {
        ensure!(
            hl_asset.sz_decimals <= 6,
            "unsupported HL sz_decimals {}",
            hl_asset.sz_decimals
        );
        ensure!(
            lighter_size_decimals <= 12 && lighter_price_decimals <= 12,
            "unsupported Lighter decimals ({lighter_size_decimals}, {lighter_price_decimals})"
        );
        Ok(Self {
            entropy_sz_decimals: hl_asset.sz_decimals,
            entropy_min_order_notional_usd: DEFAULT_HL_MIN_ORDER_NOTIONAL_USD,
            lighter_size_decimals,
            lighter_price_decimals,
            lighter_min_order_notional_usd: DEFAULT_LIGHTER_MIN_ORDER_NOTIONAL_USD,
        })
    }

    pub fn from_basis_constraints(bc: &BasisLegConstraints) -> Result<Self> {
        bc.validate()?;
        let p_norm = bc.primary_step_size.normalize();
        let h_norm = bc.hedge_step_size.normalize();
        let p_scale = p_norm.scale();
        let h_scale = h_norm.scale();
        ensure!(p_scale <= 12, "unsupported primary step scale {p_scale}");
        ensure!(h_scale <= 12, "unsupported hedge step scale {h_scale}");
        ensure!(
            p_norm == Decimal::new(1, p_scale).normalize(),
            "primary_step_size {} is not a negative power of 10",
            bc.primary_step_size
        );
        ensure!(
            h_norm == Decimal::new(1, h_scale).normalize(),
            "hedge_step_size {} is not a negative power of 10",
            bc.hedge_step_size
        );
        Ok(Self {
            entropy_sz_decimals: p_scale,
            entropy_min_order_notional_usd: bc.primary_min_order_notional_usd,
            lighter_size_decimals: u8::try_from(h_scale).context("hedge scale overflow")?,
            lighter_price_decimals: 6,
            lighter_min_order_notional_usd: bc.hedge_min_order_notional_usd,
        })
    }

    #[inline]
    pub fn entropy_step_size(&self) -> Decimal {
        Decimal::new(1, self.entropy_sz_decimals).normalize()
    }

    #[inline]
    pub fn lighter_step_size(&self) -> Decimal {
        Decimal::new(1, u32::from(self.lighter_size_decimals)).normalize()
    }

    #[inline]
    pub fn lighter_tick_size(&self) -> Decimal {
        Decimal::new(1, u32::from(self.lighter_price_decimals)).normalize()
    }

    pub fn step_for(&self, leg: SequentialLeg) -> Decimal {
        match leg {
            SequentialLeg::Entropy => self.entropy_step_size(),
            SequentialLeg::Lighter => self.lighter_step_size(),
        }
    }

    pub fn min_notional_for(&self, leg: SequentialLeg) -> f64 {
        match leg {
            SequentialLeg::Entropy => self.entropy_min_order_notional_usd,
            SequentialLeg::Lighter => self.lighter_min_order_notional_usd,
        }
    }

    pub fn to_basis_leg_constraints(&self) -> BasisLegConstraints {
        let (e_step, l_step) = (self.entropy_step_size(), self.lighter_step_size());
        BasisLegConstraints {
            primary_step_size: e_step,
            primary_min_order_size: e_step,
            primary_min_order_notional_usd: self.entropy_min_order_notional_usd,
            hedge_step_size: l_step,
            hedge_min_order_size: l_step,
            hedge_min_order_notional_usd: self.lighter_min_order_notional_usd,
            ..Default::default()
        }
    }

    pub fn quantize_shared(&self, raw_qty: Decimal) -> Result<Decimal> {
        quantize_shared_step_qty(raw_qty, self.entropy_step_size(), self.lighter_step_size())
    }

    pub fn quantize_leg_qty(&self, leg: SequentialLeg, raw_qty: Decimal) -> Result<Decimal> {
        quantize_step_qty(raw_qty, self.step_for(leg))
    }

    pub fn quantize_lighter_price(&self, raw_price: Decimal, is_buy: bool) -> Result<Decimal> {
        ensure!(raw_price > Decimal::ZERO, "Lighter price must be > 0");
        let tick = self.lighter_tick_size();
        let strategy = if is_buy {
            RoundingStrategy::ToNegativeInfinity
        } else {
            RoundingStrategy::ToPositiveInfinity
        };
        let ticks = (raw_price / tick).round_dp_with_strategy(0, strategy);
        ensure!(
            ticks > Decimal::ZERO,
            "quantized Lighter price non-positive"
        );
        Ok((ticks * tick).normalize())
    }
}

/// Runtime `growthMode` / `deployerFeeScale` policy evaluation result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEntropyMarketStatus {
    Normal,
    ReduceOnly { reason: String },
    HaltAndFlatten { reason: String },
}

/// Preflight validation for Entropy (`io:`) HIP-3 market metadata (`growthMode == "enabled"` and
/// `deployerFeeScale <= max_hl_deployer_fee_scale`).
pub fn validate_entropy_market_preflight(
    market: &HlPerpMarket,
    cfg: &EntropyLighterConfig,
) -> Result<()> {
    let fee_scale = market
        .asset
        .deployer_fee_scale
        .as_deref()
        .map(|raw| {
            raw.trim().parse::<f64>().with_context(|| {
                format!(
                    "invalid deployer_fee_scale '{raw}' for '{}'",
                    market.asset.name
                )
            })
        })
        .transpose()?;
    let meta = VenueMarketMetadata {
        venue_id: "entropy".to_owned(),
        symbol: market.asset.name.clone(),
        is_delisted: market.asset.is_delisted,
        fee_discount_mode: market.asset.growth_mode.clone(),
        fee_scale,
        oracle_price: Some(market.oracle_price),
    };
    let policy = VenuePreflightPolicy {
        require_fee_discount_mode: cfg.require_hl_growth_mode.then(|| "enabled".to_owned()),
        max_fee_scale: cfg.max_hl_deployer_fee_scale,
    };
    validate_venue_market_preflight(&meta, &policy)
}

/// Evaluate runtime `growthMode` / `deployerFeeScale` / delisting state fail-closed.
pub fn evaluate_runtime_entropy_market_policy(
    market: Option<&HlPerpMarket>,
    cfg: &EntropyLighterConfig,
) -> RuntimeEntropyMarketStatus {
    let Some(m) = market else {
        return RuntimeEntropyMarketStatus::ReduceOnly {
            reason: format!(
                "missing runtime Entropy market metadata for {}",
                cfg.hl_coin
            ),
        };
    };
    if m.asset.is_delisted {
        return RuntimeEntropyMarketStatus::HaltAndFlatten {
            reason: format!("Entropy market {} is delisted at runtime", cfg.hl_coin),
        };
    }
    match validate_entropy_market_preflight(m, cfg) {
        Ok(()) => RuntimeEntropyMarketStatus::Normal,
        Err(err) => RuntimeEntropyMarketStatus::ReduceOnly {
            reason: format!("{err:#}"),
        },
    }
}

/// Verify audited Lighter Core Standard (`0/0 bps`, `40/40/60`) & Hyperliquid base capability presence.
pub fn verified_venue_capabilities() -> Result<(VenueExecutionCapability, VenueExecutionCapability)>
{
    let caps = audited_execution_capabilities();
    let lighter = caps
        .iter()
        .find(|c| c.venue_id == "lighter" && c.tier == "standard")
        .cloned()
        .context("missing audited Lighter Core standard capability")?;
    let hl = caps
        .iter()
        .find(|c| c.venue_id == "hyperliquid" && c.tier == "base")
        .cloned()
        .context("missing audited Hyperliquid base capability")?;
    Ok((lighter, hl))
}

/// Wave A [`MultiBucketOrderBudget`] governor wiring Entropy (`SlidingWindow` + `IpReadBucketGuard`)
/// and Lighter Core Standard (`LighterStandardBudget` with `40/60s` per-[`LighterTxType`] + `60 REST/60s`
/// + optional L1-wide [`SharedQuotaBacking`]).
#[derive(Debug, Clone)]
pub struct SequentialOrderBudget {
    multi: MultiBucketOrderBudget,
    entropy_enforced: bool,
    lighter_enforced: bool,
}

impl SequentialOrderBudget {
    pub const ENTROPY_ORDERS_POOL: &'static str = "entropy_orders";
    pub const ENTROPY_IP_POOL: &'static str = "entropy_ip";
    pub const LIGHTER_STANDARD_POOL: &'static str = "lighter_standard";

    pub fn new(cfg: &EntropyLighterConfig) -> Result<Self> {
        cfg.entropy_budget.validate()?;
        cfg.lighter_budget.validate()?;

        let mut multi = MultiBucketOrderBudget::new();
        if cfg.entropy_budget.enforced {
            let mut entropy_orders = VenueOrderBudget::new(cfg.entropy_budget.order_budget)?;
            if let Some(path) = &cfg.entropy_budget.shared_quota_path {
                let backing = SharedQuotaBacking::open(path, DEFAULT_SHARED_QUOTA_CAPACITY)?;
                entropy_orders = entropy_orders.with_shared_backing(backing);
            }
            let entropy_ip = IpReadBucketGuard::new(
                cfg.entropy_budget.ip_bucket_capacity,
                cfg.entropy_budget.ip_bucket_refill_per_sec,
                cfg.entropy_budget.ip_cooldown_ms,
                cfg.entropy_budget.ip_max_consecutive_rate_limits,
            )?;
            multi = multi
                .with_pool(
                    Self::ENTROPY_ORDERS_POOL,
                    BudgetPool::SlidingWindow(entropy_orders),
                )
                .with_pool(Self::ENTROPY_IP_POOL, BudgetPool::TokenBucket(entropy_ip));
        }
        if cfg.lighter_budget.enforced {
            let mut lighter = LighterStandardBudget::new(
                cfg.lighter_budget.soft_entry_cap_rest,
                cfg.lighter_budget.cooldown_ms_on_rate_limit,
                cfg.lighter_budget.max_consecutive_rate_limits_before_halt,
            )?
            .with_tx_type_soft_cap(cfg.lighter_budget.tx_type_soft_entry_cap)?;

            if let Some(dir) = &cfg.lighter_budget.shared_quota_dir {
                let rest_backing = SharedQuotaBacking::open(
                    dir.join("lighter_rest.qta"),
                    DEFAULT_SHARED_QUOTA_CAPACITY,
                )?;
                let create_backing = SharedQuotaBacking::open(
                    dir.join("lighter_create.qta"),
                    DEFAULT_SHARED_QUOTA_CAPACITY,
                )?;
                let cancel_backing = SharedQuotaBacking::open(
                    dir.join("lighter_cancel.qta"),
                    DEFAULT_SHARED_QUOTA_CAPACITY,
                )?;
                let modify_backing = SharedQuotaBacking::open(
                    dir.join("lighter_modify.qta"),
                    DEFAULT_SHARED_QUOTA_CAPACITY,
                )?;
                lighter = lighter
                    .with_shared_backing(rest_backing)
                    .with_shared_tx_backing(LighterTxType::CreateOrder, create_backing)
                    .with_shared_tx_backing(LighterTxType::CancelOrder, cancel_backing)
                    .with_shared_tx_backing(LighterTxType::ModifyOrder, modify_backing);
            }
            multi = multi.with_pool(
                Self::LIGHTER_STANDARD_POOL,
                BudgetPool::LighterStandard(lighter),
            );
        }

        Ok(Self {
            multi,
            entropy_enforced: cfg.entropy_budget.enforced,
            lighter_enforced: cfg.lighter_budget.enforced,
        })
    }

    pub fn multi(&self) -> &MultiBucketOrderBudget {
        &self.multi
    }

    pub fn is_any_halted(&self) -> bool {
        self.multi.is_any_halted()
    }

    pub fn admit_entropy(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        order_weight: u32,
    ) -> BudgetDecision {
        if !self.entropy_enforced {
            return BudgetDecision::Allowed;
        }
        let pairs = [
            LinkedLimitWeightPair::new(Self::ENTROPY_ORDERS_POOL, order_weight),
            LinkedLimitWeightPair::unit(Self::ENTROPY_IP_POOL),
        ];
        self.multi.admit_linked(now_ms, class, &pairs)
    }

    pub fn record_entropy_dispatch(&mut self, now_ms: u64, order_weight: u32) {
        if !self.entropy_enforced {
            return;
        }
        let pairs = [
            LinkedLimitWeightPair::new(Self::ENTROPY_ORDERS_POOL, order_weight),
            LinkedLimitWeightPair::unit(Self::ENTROPY_IP_POOL),
        ];
        self.multi.record_linked_dispatch(now_ms, &pairs);
    }

    pub fn try_admit_and_record_entropy(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        order_weight: u32,
    ) -> BudgetDecision {
        if !self.entropy_enforced {
            return BudgetDecision::Allowed;
        }
        let pairs = [
            LinkedLimitWeightPair::new(Self::ENTROPY_ORDERS_POOL, order_weight),
            LinkedLimitWeightPair::unit(Self::ENTROPY_IP_POOL),
        ];
        let decision = self.multi.admit_linked(now_ms, class, &pairs);
        if decision.is_allowed() {
            self.multi.record_linked_dispatch(now_ms, &pairs);
        }
        decision
    }

    pub fn admit_lighter_tx(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        tx_type: LighterTxType,
        tx_count: u32,
    ) -> BudgetDecision {
        if !self.lighter_enforced {
            return BudgetDecision::Allowed;
        }
        match self.multi.pool_mut(Self::LIGHTER_STANDARD_POOL) {
            Some(BudgetPool::LighterStandard(l)) => l.admit_tx(now_ms, class, tx_type, tx_count),
            _ => BudgetDecision::BlockedHalted {
                consecutive_rate_limits: 0,
            },
        }
    }

    pub fn record_lighter_tx_dispatch(
        &mut self,
        now_ms: u64,
        tx_type: LighterTxType,
        tx_count: u32,
    ) {
        if !self.lighter_enforced {
            return;
        }
        if let Some(BudgetPool::LighterStandard(l)) =
            self.multi.pool_mut(Self::LIGHTER_STANDARD_POOL)
        {
            l.record_tx_dispatch(now_ms, tx_type, tx_count);
        }
    }

    pub fn try_admit_and_record_lighter_tx(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        tx_type: LighterTxType,
        tx_count: u32,
    ) -> Result<BudgetDecision> {
        if !self.lighter_enforced {
            return Ok(BudgetDecision::Allowed);
        }
        match self.multi.pool_mut(Self::LIGHTER_STANDARD_POOL) {
            Some(BudgetPool::LighterStandard(l)) => {
                l.try_admit_and_record_tx(now_ms, class, tx_type, tx_count)
            }
            _ => Ok(BudgetDecision::BlockedHalted {
                consecutive_rate_limits: 0,
            }),
        }
    }

    pub fn admit_lighter_rest(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        weight: u32,
    ) -> BudgetDecision {
        let pairs = [LinkedLimitWeightPair::new(
            Self::LIGHTER_STANDARD_POOL,
            weight,
        )];
        self.multi.admit_linked(now_ms, class, &pairs)
    }

    pub fn record_lighter_rest_dispatch(&mut self, now_ms: u64, weight: u32) {
        let pairs = [LinkedLimitWeightPair::new(
            Self::LIGHTER_STANDARD_POOL,
            weight,
        )];
        self.multi.record_linked_dispatch(now_ms, &pairs);
    }

    pub fn record_rate_limit(
        &mut self,
        leg: SequentialLeg,
        now_ms: u64,
        retry_after_ms: Option<u64>,
    ) -> bool {
        let pool_id = match leg {
            SequentialLeg::Entropy => Self::ENTROPY_ORDERS_POOL,
            SequentialLeg::Lighter => Self::LIGHTER_STANDARD_POOL,
        };
        self.multi
            .record_rate_limit(now_ms, pool_id, retry_after_ms)
            .unwrap_or(true)
    }

    pub fn record_success(&mut self, leg: SequentialLeg) {
        let pool_id = match leg {
            SequentialLeg::Entropy => Self::ENTROPY_ORDERS_POOL,
            SequentialLeg::Lighter => Self::LIGHTER_STANDARD_POOL,
        };
        let _ = self.multi.record_success(pool_id);
    }

    pub fn lighter_used_tx_weight(&mut self, now_ms: u64, tx_type: LighterTxType) -> u32 {
        match self.multi.pool_mut(Self::LIGHTER_STANDARD_POOL) {
            Some(BudgetPool::LighterStandard(l)) => l.used_tx_weight(now_ms, tx_type),
            _ => 0,
        }
    }
}

/// Terminal outcome for Perold/Kissell Implementation Shortfall (IS) attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortfallOutcome {
    PairedFilled,
    PairedFillUnverified,
    RecoveredWithinBound,
    OrphanUnwound,
    Leg1Unfilled,
}

/// Perold/Kissell Implementation Shortfall (IS) structured attribution record per intent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImplementationShortfallRecord {
    pub intent_id: String,
    pub ts_ms: u64,
    pub first_leg: SequentialLeg,
    pub hedge_leg: SequentialLeg,
    pub direction_entropy_buy: bool,
    #[serde(with = "rust_decimal::serde::str")]
    pub target_qty: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub filled_leg1_qty: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub filled_leg2_qty: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub unwind_qty: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub decision_leg1_px: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub arrival_leg1_px: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub fill_leg1_px: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub decision_leg2_px: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub fill_leg2_px: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub unwind_px: Decimal,
    pub expected_edge_bps: f64,
    pub signal_to_arrival_bps: f64,
    pub leg1_slip_bps: f64,
    pub leg2_hedge_slip_bps: f64,
    pub orphan_unwind_cost_bps: f64,
    pub explicit_fees_bps: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_source: Option<String>,
    pub funding_net_bps: f64,
    #[serde(default)]
    pub funding_reconciled: bool,
    pub total_shortfall_bps: f64,
    pub total_shortfall_usd: f64,
    #[serde(default)]
    pub fill_price_unknown: bool,
    #[serde(default)]
    pub fee_unknown: bool,
    pub outcome: ShortfallOutcome,
}

/// Input parameters for [`ImplementationShortfallRecord::compute`].
#[derive(Debug, Clone)]
pub struct ShortfallComputeInput {
    pub intent_id: String,
    pub ts_ms: u64,
    pub first_leg: SequentialLeg,
    pub direction_entropy_buy: bool,
    pub first_leg_is_buy: bool,
    pub target_qty: Decimal,
    pub filled_leg1_qty: Decimal,
    pub filled_leg2_qty: Decimal,
    pub unwind_qty: Decimal,
    pub decision_leg1_px: Decimal,
    pub arrival_leg1_px: Decimal,
    pub fill_leg1_px: Decimal,
    pub decision_leg2_px: Decimal,
    pub fill_leg2_px: Decimal,
    pub unwind_px: Decimal,
    pub expected_edge_bps: f64,
    /// Estimated from configured venue rates; this runner does not ingest paid fee records.
    pub explicit_fees_usd: f64,
    pub funding_net_bps: f64,
    pub outcome: ShortfallOutcome,
}

impl ImplementationShortfallRecord {
    pub fn compute(inp: ShortfallComputeInput) -> Self {
        let ShortfallComputeInput {
            intent_id,
            ts_ms,
            first_leg,
            direction_entropy_buy,
            first_leg_is_buy,
            target_qty,
            filled_leg1_qty,
            filled_leg2_qty,
            unwind_qty,
            decision_leg1_px,
            arrival_leg1_px,
            fill_leg1_px,
            decision_leg2_px,
            fill_leg2_px,
            unwind_px,
            expected_edge_bps,
            explicit_fees_usd,
            funding_net_bps,
            outcome,
        } = inp;
        let sign1 = if first_leg_is_buy { 1.0 } else { -1.0 };
        let sign2 = -sign1;
        let d1 = decision_leg1_px.to_f64().unwrap_or(0.0);
        let a1 = arrival_leg1_px.to_f64().unwrap_or(d1);
        let f1 = fill_leg1_px.to_f64().unwrap_or(a1);
        let d2 = decision_leg2_px.to_f64().unwrap_or(0.0);
        let f2 = fill_leg2_px.to_f64().unwrap_or(d2);
        let uw = unwind_px.to_f64().unwrap_or(f1);

        let signal_to_arrival_bps = if d1 > 0.0 && a1 > 0.0 {
            sign1 * ((a1 - d1) / d1) * 10_000.0
        } else {
            0.0
        };
        let leg1_slip_bps = if a1 > 0.0 && f1 > 0.0 && filled_leg1_qty > Decimal::ZERO {
            sign1 * ((f1 - a1) / a1) * 10_000.0
        } else {
            0.0
        };
        let ref_qty = filled_leg1_qty.max(target_qty).to_f64().unwrap_or(0.0);
        let weight = |qty: Decimal| {
            if ref_qty > 0.0 {
                qty.to_f64().unwrap_or(0.0) / ref_qty
            } else {
                0.0
            }
        };
        let leg2_hedge_slip_bps = if d2 > 0.0 && f2 > 0.0 && filled_leg2_qty > Decimal::ZERO {
            weight(filled_leg2_qty) * sign2 * ((f2 - d2) / d2) * 10_000.0
        } else {
            0.0
        };
        let orphan_unwind_cost_bps = if f1 > 0.0 && uw > 0.0 && unwind_qty > Decimal::ZERO {
            // Unwinding first leg against fill_leg1_px: adverse move + spread is positive shortfall.
            weight(unwind_qty) * sign1 * ((f1 - uw) / f1) * 10_000.0
        } else {
            0.0
        };

        let ref_notional_usd = {
            let q = filled_leg1_qty.max(target_qty).to_f64().unwrap_or(0.0);
            let px = f1.max(d1);
            q * px
        };
        let explicit_fees_bps = if ref_notional_usd > 0.0 && explicit_fees_usd.is_finite() {
            (explicit_fees_usd / ref_notional_usd) * 10_000.0
        } else {
            0.0
        };

        let total_shortfall_bps = signal_to_arrival_bps
            + leg1_slip_bps
            + leg2_hedge_slip_bps
            + orphan_unwind_cost_bps
            + explicit_fees_bps
            - funding_net_bps;
        let total_shortfall_usd = ref_notional_usd * (total_shortfall_bps / 10_000.0);

        let fill_price_unknown = (filled_leg1_qty > Decimal::ZERO && fill_leg1_px <= Decimal::ZERO)
            || (filled_leg2_qty > Decimal::ZERO && fill_leg2_px <= Decimal::ZERO)
            || (unwind_qty > Decimal::ZERO && unwind_px <= Decimal::ZERO);
        let any_fill = filled_leg1_qty > Decimal::ZERO
            || filled_leg2_qty > Decimal::ZERO
            || unwind_qty > Decimal::ZERO;
        let fee_unknown = any_fill || !explicit_fees_usd.is_finite();

        Self {
            intent_id,
            ts_ms,
            first_leg,
            hedge_leg: first_leg.other(),
            direction_entropy_buy,
            target_qty,
            filled_leg1_qty,
            filled_leg2_qty,
            unwind_qty,
            decision_leg1_px,
            arrival_leg1_px,
            fill_leg1_px,
            decision_leg2_px,
            fill_leg2_px,
            unwind_px,
            expected_edge_bps,
            signal_to_arrival_bps,
            leg1_slip_bps,
            leg2_hedge_slip_bps,
            orphan_unwind_cost_bps,
            explicit_fees_bps,
            fee_source: any_fill.then(|| "configured_rate".to_owned()),
            funding_net_bps,
            funding_reconciled: false,
            total_shortfall_bps,
            total_shortfall_usd,
            fill_price_unknown,
            fee_unknown,
            outcome,
        }
    }

    pub fn to_log_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            serde_json::json!({"intent_id": self.intent_id, "fee_unknown": true}).to_string()
        })
    }
}

/// Active Leg 1 awaiting authoritative fill confirmation prior to Leg 2 dispatch.
#[derive(Debug, Clone, PartialEq)]
pub struct Leg1Pending {
    pub intent_id: String,
    pub leg: SequentialLeg,
    pub client_id: String,
    pub is_entry: bool,
    pub is_exit: bool,
    pub direction_entropy_buy: bool,
    pub first_leg_is_buy: bool,
    pub requested_qty: Decimal,
    pub limit_price: Decimal,
    pub paired_leg2_limit_px: Decimal,
    pub decision_leg1_px: Decimal,
    pub decision_leg2_px: Decimal,
    pub expected_edge_bps: f64,
    pub dispatched_at_ms: u64,
    /// Track 02 uses `Alo` for configured passive entries and exits. Other first legs use `Ioc`.
    pub time_in_force: OmsTimeInForce,
}

/// Active Leg 2 hedge dispatched strictly AFTER Leg 1 confirmed fill quantity.
#[derive(Debug, Clone, PartialEq)]
pub struct Leg2Pending {
    pub intent_id: String,
    pub leg1: SequentialLeg,
    pub leg2: SequentialLeg,
    pub leg2_client_id: String,
    pub is_entry: bool,
    pub is_exit: bool,
    pub direction_entropy_buy: bool,
    pub leg1_is_buy: bool,
    pub leg1_filled_qty: Decimal,
    /// Venue-reported Leg 1 VWAP; zero when the venue did not report one.
    pub leg1_avg_px: Decimal,
    /// Leg 1 limit, a conservative execution-price bound after venue rounding.
    pub leg1_limit_px: Decimal,
    /// Leg 1 was post-only and charged the primary maker fee.
    pub leg1_passive: bool,
    pub leg1_fee_usd: f64,
    pub leg2_target_qty: Decimal,
    pub leg2_is_buy: bool,
    pub leg2_limit_px: Decimal,
    pub decision_leg1_px: Decimal,
    pub decision_leg2_px: Decimal,
    pub expected_edge_bps: f64,
    pub leg1_filled_at_ms: u64,
    pub leg2_dispatched_at_ms: u64,
}

/// Active single-leg orphan awaiting bounded protective unwind within `100 ms`.
#[derive(Debug, Clone, PartialEq)]
pub struct OrphanPending {
    pub intent_id: String,
    pub orphan_leg: SequentialLeg,
    pub orphan_is_buy: bool,
    pub direction_entropy_buy: bool,
    pub orphan_qty: Decimal,
    attribution: OrphanAttribution,
    pub leg1_avg_px: Decimal,
    pub leg1_limit_px: Decimal,
    pub leg1_passive: bool,
    pub leg1_fee_usd: f64,
    pub decision_leg1_px: Decimal,
    pub decision_leg2_px: Decimal,
    pub expected_edge_bps: f64,
    pub orphan_since_ms: u64,
    pub last_attempt_ms: Option<u64>,
    pub retries: u32,
    pub active_unwind_client_id: Option<String>,
    pub active_unwind_leg: Option<SequentialLeg>,
    pub active_unwind_limit_px: Option<Decimal>,
    pub is_exit_orphan: bool,
}

/// Deterministic `SequentialBounded` state machine phase.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum SequentialState {
    #[default]
    Idle,
    Leg1InFlight(Leg1Pending),
    Leg2HedgeInFlight(Leg2Pending),
    OrphanUnwindActive(OrphanPending),
}

/// Action emitted by [`SequentialBasisEngine`] to the live/shadow execution harness.
#[derive(Debug, Clone, PartialEq)]
pub enum SequentialAction {
    Hold {
        reason: &'static str,
    },
    DispatchLeg1 {
        intent_id: String,
        leg: SequentialLeg,
        client_id: String,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        is_entry: bool,
        is_exit: bool,
        reduce_only: bool,
        time_in_force: OmsTimeInForce,
    },
    DispatchLeg2 {
        intent_id: String,
        leg: SequentialLeg,
        client_id: String,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        is_entry: bool,
        is_exit: bool,
        reduce_only: bool,
    },
    DispatchOrphanUnwind {
        intent_id: String,
        leg: SequentialLeg,
        client_id: String,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        time_in_force: OmsTimeInForce,
        passive_post_only_qty: Decimal,
        passive_limit_price: Option<Decimal>,
        reduce_only: bool,
        is_abort_flatten: bool,
        reason: String,
    },
    EmergencyReduceLeg {
        leg: SequentialLeg,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        reduce_only: bool,
    },
    HaltAndFlatten {
        net_delta_base: f64,
        elapsed_ms: u64,
        reason: String,
    },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SequentialBasisCounters {
    pub entries_emitted: u64,
    pub exits_emitted: u64,
    pub leg1_dispatched: u64,
    pub leg1_fills: u64,
    pub leg1_unfilled: u64,
    pub leg2_dispatched: u64,
    pub leg2_fills: u64,
    pub orphan_events: u64,
    pub orphan_unwinds_dispatched: u64,
    pub orphan_bounded_hedges: u64,
    pub orphan_abort_flattens: u64,
    pub residual_reserve_blocked_entries: u64,
    pub rate_limit_blocked_entries: u64,
    pub pretrade_risk_blocked_entries: u64,
    pub session_band_blocked_entries: u64,
    pub growth_mode_blocked_entries: u64,
    pub corp_action_blocked_entries: u64,
    pub leung_li_blocked: u64,
    pub persist_reset_count: u64,
    pub toxicity_blocked_entries: u64,
    pub track02_depth_clipped_entries: u64,
    pub track02_hybrid_hedge_plans: u64,
    pub track02_carry_holds: u64,
    pub track02_carry_urgent_flattens: u64,
    pub portfolio_downsized_entries: u64,
}

/// Core `entropy_x_lighter` `SequentialBounded` basis engine unifying [`BasisCoreEngine`],
/// [`UnifiedOms`], [`PreTradeRiskPipeline`], [`SequentialOrderBudget`], [`SlowBandTracker`],
/// [`CorporateActionGuard`], runtime `growthMode`/`deployerFeeScale` policy, `$500` residual
/// reserve gate, `100 ms` bounded orphan unwind, and Perold/Kissell IS attribution.
#[derive(Debug)]
pub struct SequentialBasisEngine {
    primary_venue_id: VenueId,
    config: EntropyLighterConfig,
    constraints: SequentialLegConstraints,
    core: BasisCoreEngine,
    oms: UnifiedOms,
    risk_pipeline: PreTradeRiskPipeline,
    budget: SequentialOrderBudget,
    slow_band: SlowBandTracker,
    corp_action: Option<CorporateActionGuard>,
    entropy_policy: RuntimeEntropyMarketStatus,
    state: SequentialState,
    inv_entropy: Decimal,
    inv_lighter: Decimal,
    entropy_market_id: VenueMarketId,
    lighter_market_id: VenueMarketId,
    intent_seq: u64,
    hl_cloid_namespace: u64,
    session_epoch: u16,
    last_monotonic_ns: u64,
    entry_admission_enabled: bool,
    position_opened_ms: Option<u64>,
    pub(super) passive_exit_cooldown_until_ms: u64,
    pub counters: SequentialBasisCounters,
    is_records: Vec<ImplementationShortfallRecord>,
}

/// Snapshot input for [`SequentialBasisEngine::on_books_with_context`].
#[derive(Clone, Copy)]
pub struct SequentialBooksInput<'a> {
    pub now_ms: u64,
    pub mono_ns: u64,
    pub entropy_book: &'a NormalizedLegBook,
    pub lighter_book: &'a NormalizedLegBook,
    pub daily_loss: &'a DailyLossGuard,
    pub reference_oracle_px: Option<Decimal>,
}

/// Terminal execution report input for [`SequentialBasisEngine::on_leg1_terminal`],
/// [`SequentialBasisEngine::on_leg2_terminal`], and [`SequentialBasisEngine::on_orphan_unwind_terminal`].
#[derive(Clone, Copy)]
pub struct SequentialLegTerminalInput<'a> {
    pub now_ms: u64,
    pub mono_ns: u64,
    pub client_id: &'a str,
    pub venue_order_id: Option<&'a str>,
    pub filled_qty: Decimal,
    pub avg_fill_px: Decimal,
    pub fee_usd: f64,
    pub status_label: &'a str,
    pub entropy_book: &'a NormalizedLegBook,
    pub lighter_book: &'a NormalizedLegBook,
    pub daily_loss: &'a DailyLossGuard,
}

struct OmsTerminalSettleInput<'a> {
    leg: SequentialLeg,
    client_id: &'a str,
    trade_id: String,
    venue_order_id: Option<&'a str>,
    is_buy: bool,
    filled_qty: Decimal,
    fill_px: Decimal,
    fee_usd: f64,
    mono_ns: u64,
}

struct SequentialLeg1Plan<'a> {
    now_ms: u64,
    mono_ns: MonotonicNs,
    entropy_book: &'a NormalizedLegBook,
    lighter_book: &'a NormalizedLegBook,
    daily_loss: &'a DailyLossGuard,
    is_entry: bool,
    is_exit: bool,
    allow_passive_exit: bool,
    direction_entropy_buy: bool,
    qty: Decimal,
    entropy_limit_px: Decimal,
    lighter_limit_px: Decimal,
    expected_edge_bps: f64,
}

struct OrphanStateEntry<'a> {
    now_ms: u64,
    orphan_since_ms: u64,
    mono_ns: u64,
    intent_id: String,
    orphan_leg: SequentialLeg,
    orphan_is_buy: bool,
    direction_entropy_buy: bool,
    orphan_qty: Decimal,
    attribution: OrphanAttribution,
    leg1_avg_px: Decimal,
    leg1_limit_px: Decimal,
    leg1_passive: bool,
    accumulated_fee_usd: f64,
    decision_leg1_px: Decimal,
    decision_leg2_px: Decimal,
    expected_edge_bps: f64,
    is_exit_orphan: bool,
    entropy_book: &'a NormalizedLegBook,
    lighter_book: &'a NormalizedLegBook,
    daily_loss: &'a DailyLossGuard,
}

impl SequentialBasisEngine {
    pub fn new(
        config: EntropyLighterConfig,
        constraints: SequentialLegConstraints,
        entropy_asset_id: u32,
        session_epoch: u16,
    ) -> Result<Self> {
        let basis_constraints = constraints.to_basis_leg_constraints();
        Self::with_basis_constraints(
            config,
            constraints,
            basis_constraints,
            entropy_asset_id,
            session_epoch,
        )
    }

    pub fn with_basis_constraints(
        config: EntropyLighterConfig,
        constraints: SequentialLegConstraints,
        basis_constraints: BasisLegConstraints,
        entropy_asset_id: u32,
        session_epoch: u16,
    ) -> Result<Self> {
        let floor = basis_constraints
            .primary_min_order_notional_usd
            .min(basis_constraints.hedge_min_order_notional_usd)
            .min(config.clip_usd)
            .min(config.canary_max_order_usd)
            .max(1e-6);
        config.validate_with_min_order_notional(floor)?;
        let core = BasisCoreEngine::new(config.to_basis_core_config(), basis_constraints)?;
        let budget = SequentialOrderBudget::new(&config)?;
        let risk_pipeline = PreTradeRiskPipeline::new(config.max_notional_usd)?;
        let slow_band = SlowBandTracker::new(config.slow_band.clone());
        let corp_action = config.corporate_actions.build_static_guard(&config.hl_coin);
        let lighter_mkt = u32::try_from(config.lighter_market_id)
            .context("lighter_market_id does not fit VenueMarketId(u32)")?;

        Ok(Self {
            primary_venue_id: config.primary_venue()?.0,
            config,
            constraints,
            core,
            oms: UnifiedOms::new(),
            risk_pipeline,
            budget,
            slow_band,
            corp_action,
            entropy_policy: RuntimeEntropyMarketStatus::Normal,
            state: SequentialState::Idle,
            inv_entropy: Decimal::ZERO,
            inv_lighter: Decimal::ZERO,
            entropy_market_id: VenueMarketId(entropy_asset_id),
            lighter_market_id: VenueMarketId(lighter_mkt),
            intent_seq: 0,
            hl_cloid_namespace: u64::from(session_epoch),
            session_epoch,
            last_monotonic_ns: 0,
            entry_admission_enabled: true,
            position_opened_ms: None,
            passive_exit_cooldown_until_ms: 0,
            counters: SequentialBasisCounters::default(),
            is_records: Vec::new(),
        })
    }

    pub fn set_entry_admission_enabled(&mut self, enabled: bool) {
        self.entry_admission_enabled = enabled;
    }

    pub(crate) fn is_position_timed_out(&self, now_ms: u64) -> bool {
        self.position_opened_ms
            .is_some_and(|t| now_ms.saturating_sub(t) >= self.config.max_hold_ms)
    }

    pub fn config(&self) -> &EntropyLighterConfig {
        &self.config
    }

    pub fn constraints(&self) -> SequentialLegConstraints {
        self.constraints
    }

    pub fn set_constraints(&mut self, constraints: SequentialLegConstraints) {
        self.constraints = constraints;
        self.core
            .set_constraints(constraints.to_basis_leg_constraints());
    }

    pub fn state(&self) -> &SequentialState {
        &self.state
    }

    pub fn oms(&self) -> &UnifiedOms {
        &self.oms
    }

    pub fn oms_mut(&mut self) -> &mut UnifiedOms {
        &mut self.oms
    }

    pub fn risk_pipeline(&self) -> &PreTradeRiskPipeline {
        &self.risk_pipeline
    }

    pub fn risk_pipeline_mut(&mut self) -> &mut PreTradeRiskPipeline {
        &mut self.risk_pipeline
    }

    pub fn budget(&self) -> &SequentialOrderBudget {
        &self.budget
    }

    pub fn budget_mut(&mut self) -> &mut SequentialOrderBudget {
        &mut self.budget
    }

    pub fn core(&self) -> &BasisCoreEngine {
        &self.core
    }

    pub fn inv_entropy(&self) -> Decimal {
        self.inv_entropy
    }

    pub fn inv_lighter(&self) -> Decimal {
        self.inv_lighter
    }

    pub fn set_corporate_action(&mut self, guard: Option<CorporateActionGuard>) {
        self.corp_action = guard;
    }

    pub fn corporate_action(&self) -> Option<&CorporateActionGuard> {
        self.corp_action.as_ref()
    }

    pub fn update_entropy_market_policy(&mut self, market: Option<&HlPerpMarket>) {
        self.entropy_policy = evaluate_runtime_entropy_market_policy(market, &self.config);
        match &self.entropy_policy {
            RuntimeEntropyMarketStatus::Normal => {
                let _ = self
                    .risk_pipeline
                    .reset_defensive_mode_if_unfaulted(DefensiveMode::Normal);
            }
            RuntimeEntropyMarketStatus::ReduceOnly { .. } => {
                self.risk_pipeline
                    .set_defensive_mode(DefensiveMode::ReduceOnly);
            }
            RuntimeEntropyMarketStatus::HaltAndFlatten { .. } => {
                self.risk_pipeline.set_defensive_mode(DefensiveMode::Halted);
            }
        }
    }

    pub fn entropy_market_policy(&self) -> &RuntimeEntropyMarketStatus {
        &self.entropy_policy
    }

    pub fn drain_is_records(&mut self) -> Vec<ImplementationShortfallRecord> {
        std::mem::take(&mut self.is_records)
    }

    pub fn is_records(&self) -> &[ImplementationShortfallRecord] {
        &self.is_records
    }

    pub fn reconcile_positions(
        &mut self,
        inv_entropy: Decimal,
        inv_lighter: Decimal,
        entropy_rx_ms: u64,
        lighter_rx_ms: u64,
        now_ms: u64,
    ) {
        self.inv_entropy = inv_entropy;
        self.inv_lighter = inv_lighter;
        if inv_entropy.is_zero() && inv_lighter.is_zero() {
            self.position_opened_ms = None;
        } else if self.position_opened_ms.is_none() && now_ms > 0 {
            self.position_opened_ms = Some(now_ms);
        }
        self.core.reconcile_positions(
            inv_entropy,
            inv_lighter,
            entropy_rx_ms,
            lighter_rx_ms,
            now_ms,
        );
    }

    /// Journals have independent epoch counters even when their venue account is shared.
    pub(crate) fn use_live_cloid_namespace(&mut self) {
        self.hl_cloid_namespace = uuid::Uuid::new_v4().as_u64_pair().0;
    }

    /// Allocate a formatted venue client order ID (`HyperliquidCloid` or Lighter slug).
    pub fn allocate_client_id(&mut self, leg: SequentialLeg) -> String {
        self.next_intent_and_client_id(leg).1
    }

    fn next_intent_and_client_id(&mut self, leg: SequentialLeg) -> (String, String) {
        self.intent_seq = self.intent_seq.saturating_add(1);
        let seq = self.intent_seq;
        let intent_id = format!("el-{:04x}-{seq:08x}", self.session_epoch);
        let client_id = match leg {
            SequentialLeg::Entropy => {
                crate::execution::types::HyperliquidCloid::format(self.hl_cloid_namespace, seq)
                    .to_string()
            }
            SequentialLeg::Lighter => format!("l-{:04x}-{seq:012x}", self.session_epoch),
        };
        (intent_id, client_id)
    }

    fn next_mono(&mut self, mono_ns: u64) -> MonotonicNs {
        let clamped = mono_ns.max(self.last_monotonic_ns);
        self.last_monotonic_ns = clamped;
        MonotonicNs(clamped)
    }

    fn market_id_for(&self, leg: SequentialLeg) -> VenueMarketId {
        match leg {
            SequentialLeg::Entropy => self.entropy_market_id,
            SequentialLeg::Lighter => self.lighter_market_id,
        }
    }

    /// Compute current worst-case reserved (in-flight / unconfirmed) + unclosed residual USD notional.
    pub fn current_worst_case_residual_usd(
        &self,
        entropy_mid: Decimal,
        lighter_mid: Decimal,
    ) -> f64 {
        let ref_px = entropy_mid.max(lighter_mid).to_f64().unwrap_or(0.0);
        if !ref_px.is_finite() || ref_px <= 0.0 {
            return f64::INFINITY;
        }
        let reserved_qty = self.oms.total_reserved_qty(None, None);
        let unclosed_qty = (self.inv_entropy + self.inv_lighter).abs();
        let reserved_usd = reserved_qty.to_f64().unwrap_or(f64::MAX) * ref_px;
        let unclosed_usd = unclosed_qty.to_f64().unwrap_or(f64::MAX) * ref_px;
        reserved_usd + unclosed_usd
    }

    fn check_residual_reserve_gate(
        &self,
        candidate_qty: Decimal,
        candidate_limit_px: Decimal,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
    ) -> bool {
        let e_mid = (entropy_book.bid_px + entropy_book.ask_px) * Decimal::new(5, 1);
        let l_mid = (lighter_book.bid_px + lighter_book.ask_px) * Decimal::new(5, 1);
        let current = self.current_worst_case_residual_usd(e_mid, l_mid);
        let cand_px = candidate_limit_px
            .max(e_mid)
            .max(l_mid)
            .to_f64()
            .unwrap_or(f64::INFINITY);
        let candidate_usd = candidate_qty.to_f64().unwrap_or(f64::MAX) * cand_px;
        (current + candidate_usd) <= self.config.max_worst_case_residual_notional_usd + 1e-9
    }

    fn admit_budget_for(
        &mut self,
        leg: SequentialLeg,
        now_ms: u64,
        class: OrderIntentClass,
        tx_type: LighterTxType,
    ) -> BudgetDecision {
        match leg {
            SequentialLeg::Entropy => self.budget.admit_entropy(now_ms, class, 1),
            SequentialLeg::Lighter => self.budget.admit_lighter_tx(now_ms, class, tx_type, 1),
        }
    }

    fn try_admit_and_record_leg_tx(
        &mut self,
        leg: SequentialLeg,
        now_ms: u64,
        class: OrderIntentClass,
        tx_type: LighterTxType,
    ) -> BudgetDecision {
        match leg {
            SequentialLeg::Entropy => self.budget.try_admit_and_record_entropy(now_ms, class, 1),
            SequentialLeg::Lighter => self
                .budget
                .try_admit_and_record_lighter_tx(now_ms, class, tx_type, 1)
                .unwrap_or(BudgetDecision::BlockedHalted {
                    consecutive_rate_limits: 0,
                }),
        }
    }

    fn evaluate_risk_gate(
        &mut self,
        intent: ExecutionIntentKind,
        mono_ns: MonotonicNs,
        projected_exposure_usd: f64,
        daily_loss: &DailyLossGuard,
        rate_budget_allowed: bool,
    ) -> RiskVerdict {
        self.risk_pipeline.evaluate(&RiskCheckInput {
            intent,
            monotonic_ns: mono_ns,
            projected_exposure_usd,
            daily_loss_breached: daily_loss.risk_scale() <= 0.0,
            // SequentialBasisEngine gates liveness via heartbeat/CancelLease, not venue account DMS.
            dms_valid: true,
            rate_budget_allowed,
        })
    }

    fn book_for<'a>(
        leg: SequentialLeg,
        entropy: &'a NormalizedLegBook,
        lighter: &'a NormalizedLegBook,
    ) -> &'a NormalizedLegBook {
        match leg {
            SequentialLeg::Entropy => entropy,
            SequentialLeg::Lighter => lighter,
        }
    }

    fn quantize_leg_limit_price(
        &self,
        leg: SequentialLeg,
        raw_px: Decimal,
        is_buy: bool,
    ) -> Result<Decimal> {
        match leg {
            SequentialLeg::Entropy => Ok(raw_px),
            SequentialLeg::Lighter => self.constraints.quantize_lighter_price(raw_px, is_buy),
        }
    }

    fn settle_oms_order_terminal(&mut self, inp: OmsTerminalSettleInput<'_>) {
        let OmsTerminalSettleInput {
            leg,
            client_id,
            trade_id,
            venue_order_id,
            is_buy,
            filled_qty,
            fill_px,
            fee_usd,
            mono_ns,
        } = inp;
        let _ = self.oms.on_gateway_accepted_202(client_id, venue_order_id);
        let id_ref = OmsOrderIdRef::ClientId(client_id);
        if filled_qty > Decimal::ZERO {
            let _ = self.oms.on_fill(OmsFill {
                trade_id,
                order_id: venue_order_id.map(str::to_owned),
                client_id: Some(client_id.to_owned()),
                venue_id: self.venue_id_for(leg),
                market_id: self.market_id_for(leg),
                side: if is_buy { OmsSide::Buy } else { OmsSide::Sell },
                fill_qty: filled_qty,
                fill_price: fill_px,
                fee: Decimal::from_f64_retain(fee_usd.max(0.0)).unwrap_or(Decimal::ZERO),
                timestamp_ns: mono_ns,
            });
        }
        let _ = self.oms.on_reconciled_absent(id_ref, filled_qty);
        let _ = self.oms.confirm_fill_coverage(id_ref, filled_qty);
    }

    /// Evaluate books and state machine on every tick with optional portfolio/budget gate.
    pub(crate) fn on_books_with_portfolio_gate(
        &mut self,
        inp: SequentialBooksInput<'_>,
        ctx: BasisMarketContext<'_>,
        gate: SequentialEntryGate<'_>,
    ) -> SequentialAction {
        let regime = ctx
            .session_regime_override
            .unwrap_or_else(|| session_regime_at(inp.now_ms));
        let mono = MonotonicNs(inp.mono_ns);
        self.last_monotonic_ns = self.last_monotonic_ns.max(inp.mono_ns);

        if let RuntimeEntropyMarketStatus::HaltAndFlatten { reason } = &self.entropy_policy {
            let net = (self.inv_entropy + self.inv_lighter)
                .to_f64()
                .unwrap_or(0.0);
            return SequentialAction::HaltAndFlatten {
                net_delta_base: net,
                elapsed_ms: 0,
                reason: reason.clone(),
            };
        }

        if let Some(guard) = self.corp_action.as_ref()
            && guard.force_flat(inp.now_ms as i64)
        {
            if self.inv_entropy.abs() > Decimal::ZERO || self.inv_lighter.abs() > Decimal::ZERO {
                return SequentialAction::HaltAndFlatten {
                    net_delta_base: (self.inv_entropy + self.inv_lighter)
                        .to_f64()
                        .unwrap_or(0.0),
                    elapsed_ms: 0,
                    reason: format!("corporate_action_force_flat:{}", guard.symbol),
                };
            }
            return SequentialAction::Hold {
                reason: "corporate_action_force_flat",
            };
        }

        match &self.state {
            SequentialState::Leg1InFlight(_) => {
                return SequentialAction::Hold {
                    reason: "awaiting_leg1_fill",
                };
            }
            SequentialState::Leg2HedgeInFlight(_) => {
                return SequentialAction::Hold {
                    reason: "awaiting_leg2_hedge",
                };
            }
            SequentialState::OrphanUnwindActive(_) => {
                return self.evaluate_active_orphan_unwind(
                    inp.now_ms,
                    mono,
                    inp.entropy_book,
                    inp.lighter_book,
                    inp.daily_loss,
                );
            }
            SequentialState::Idle => {}
        }

        let e_mid = (inp.entropy_book.bid_px + inp.entropy_book.ask_px) * Decimal::new(5, 1);
        let l_mid = (inp.lighter_book.bid_px + inp.lighter_book.ask_px) * Decimal::new(5, 1);
        let raw_mid_basis_bps = if e_mid > Decimal::ZERO && l_mid > Decimal::ZERO {
            ((l_mid - e_mid) / e_mid).to_f64().unwrap_or(0.0) * 10_000.0
        } else {
            0.0
        };
        let sb_ok = !self.config.slow_band_enabled || {
            let now_i64 = inp.now_ms as i64;
            self.slow_band.observe(now_i64, raw_mid_basis_bps, regime);
            let corp = self.corp_action.as_ref();
            self.slow_band
                .evaluate(now_i64, raw_mid_basis_bps, regime, corp, None)
                .allows_open
        };
        let mut open_block_reason: Option<&'static str> = None;
        if let RuntimeEntropyMarketStatus::ReduceOnly { .. } = &self.entropy_policy {
            self.counters.growth_mode_blocked_entries += 1;
            open_block_reason = Some("entropy_growth_mode_or_fee_scale_blocked");
        } else if let Some(guard) = self.corp_action.as_ref()
            && !guard.allows_open(inp.now_ms as i64)
        {
            self.counters.corp_action_blocked_entries += 1;
            open_block_reason = Some("corporate_action_open_halted");
        } else if !sb_ok {
            open_block_reason = Some("slow_band_open_blocked");
        }

        let primary_lease_ok = open_block_reason.is_none();
        let action = self.core.on_books_with_context(
            crate::strategy::basis_core::BasisCoreBooksInput {
                now_ms: inp.now_ms,
                primary: inp.entropy_book,
                hedge: inp.lighter_book,
                daily_loss: inp.daily_loss,
                primary_lease_ok,
                reference_oracle_px: inp.reference_oracle_px,
                regime,
            },
            ctx,
        );
        let (now_ms, entropy_book, lighter_book, daily_loss) = (
            inp.now_ms,
            inp.entropy_book,
            inp.lighter_book,
            inp.daily_loss,
        );
        self.counters.leung_li_blocked = self.core.counters.leung_li_blocked;
        self.counters.persist_reset_count = self.core.counters.persist_reset_count;
        self.counters.toxicity_blocked_entries = self.core.counters.toxicity_blocked_entries;

        if matches!(
            action,
            BasisCoreAction::Hold { .. } | BasisCoreAction::EnterPairIoc { .. }
        ) && let Some(act) = self.try_track02_urgent_carry_flatten(
            now_ms,
            mono,
            entropy_book,
            lighter_book,
            daily_loss,
            ctx.funding_clock,
            raw_mid_basis_bps.abs(),
        ) {
            return act;
        }

        match action {
            BasisCoreAction::Hold { reason } => self.handle_basis_hold_action(
                now_ms,
                mono,
                entropy_book,
                lighter_book,
                daily_loss,
                open_block_reason,
                reason,
            ),
            BasisCoreAction::HaltAndFlatten {
                net_delta_base,
                elapsed_ms,
                reason,
            } => SequentialAction::HaltAndFlatten {
                net_delta_base,
                elapsed_ms,
                reason,
            },
            BasisCoreAction::EmergencyReducePrimary {
                is_buy,
                qty,
                limit_price,
                reduce_only,
            } => {
                let q = self
                    .constraints
                    .quantize_leg_qty(SequentialLeg::Entropy, qty)
                    .unwrap_or(Decimal::ZERO);
                if q <= Decimal::ZERO {
                    return SequentialAction::Hold {
                        reason: "emergency_reduce_below_step",
                    };
                }
                self.reconcile_core_idle_after_skip();
                SequentialAction::EmergencyReduceLeg {
                    leg: SequentialLeg::Entropy,
                    is_buy,
                    qty: q,
                    limit_price,
                    reduce_only,
                }
            }
            BasisCoreAction::EmergencyReduceHedge {
                is_buy,
                qty,
                limit_price,
                reduce_only,
            } => {
                let q = self
                    .constraints
                    .quantize_leg_qty(SequentialLeg::Lighter, qty)
                    .unwrap_or(Decimal::ZERO);
                let l_px = self
                    .quantize_leg_limit_price(SequentialLeg::Lighter, limit_price, is_buy)
                    .unwrap_or(limit_price);
                if q <= Decimal::ZERO {
                    return SequentialAction::Hold {
                        reason: "emergency_reduce_below_step",
                    };
                }
                self.reconcile_core_idle_after_skip();
                SequentialAction::EmergencyReduceLeg {
                    leg: SequentialLeg::Lighter,
                    is_buy,
                    qty: q,
                    limit_price: l_px,
                    reduce_only,
                }
            }
            BasisCoreAction::ExitPairIoc {
                direction_primary_buy,
                qty,
                mut primary_limit_px,
                mut hedge_limit_px,
                timed_out,
            } => {
                let mut urgent_flatten = false;
                if let Some(ext) = self.config.track02_extensions {
                    let rem_bps = raw_mid_basis_bps.abs();
                    let held_ms = now_ms.saturating_sub(self.position_opened_ms.unwrap_or(now_ms));
                    match evaluate_track02_carry_exit_from_clock(
                        &ext,
                        ctx.funding_clock,
                        self.inv_entropy >= Decimal::ZERO,
                        rem_bps,
                        held_ms,
                    ) {
                        Some(FundingCarryExitDecision::HoldForCarry) if !timed_out => {
                            self.counters.track02_carry_holds += 1;
                            self.reconcile_core_idle_after_skip();
                            return SequentialAction::Hold {
                                reason: "track02_hold_for_carry",
                            };
                        }
                        Some(FundingCarryExitDecision::UrgentFlatten) => {
                            urgent_flatten = true;
                            self.counters.track02_carry_urgent_flattens += 1;
                            let slip = Decimal::from_f64_retain(
                                self.config.orphan_unwind.flatten_slippage_bps / 10_000.0,
                            )
                            .unwrap_or(Decimal::ZERO);
                            primary_limit_px = if direction_primary_buy {
                                entropy_book.ask_px * (Decimal::ONE + slip)
                            } else {
                                entropy_book.bid_px * (Decimal::ONE - slip)
                            };
                            hedge_limit_px = if !direction_primary_buy {
                                lighter_book.ask_px * (Decimal::ONE + slip)
                            } else {
                                lighter_book.bid_px * (Decimal::ONE - slip)
                            };
                        }
                        Some(FundingCarryExitDecision::HoldForCarry)
                        | Some(FundingCarryExitDecision::PassiveUnwind)
                        | None => {}
                    }
                }
                self.prepare_sequential_leg1_with_gate(
                    SequentialLeg1Plan {
                        now_ms,
                        mono_ns: mono,
                        entropy_book,
                        lighter_book,
                        daily_loss,
                        is_entry: false,
                        is_exit: true,
                        allow_passive_exit: !timed_out
                            && !urgent_flatten
                            && self.entry_admission_enabled
                            && self
                                .config
                                .track02_extensions
                                .is_none_or(|e| e.leg1_early_passive_exit_bp.is_none()),
                        direction_entropy_buy: direction_primary_buy,
                        qty,
                        entropy_limit_px: primary_limit_px,
                        lighter_limit_px: hedge_limit_px,
                        expected_edge_bps: 0.0,
                    },
                    0.0,
                    0.0,
                    SequentialEntryGate::default(),
                )
            }
            BasisCoreAction::EnterPairIoc {
                direction_primary_buy,
                qty,
                primary_limit_px,
                hedge_limit_px,
                raw_edge_bp,
                req_edge_bp,
                ..
            } => {
                if !self.entry_admission_enabled {
                    self.reconcile_core_idle_after_skip();
                    return SequentialAction::Hold {
                        reason: "entry_admission_disabled",
                    };
                }
                let active_entry_bp = if self.config.session_bands.enabled {
                    self.config.session_bands.active_band(regime).entry_bp
                } else {
                    self.config.entry_bp
                };
                self.prepare_sequential_leg1_with_gate(
                    SequentialLeg1Plan {
                        now_ms,
                        mono_ns: mono,
                        entropy_book,
                        lighter_book,
                        daily_loss,
                        is_entry: true,
                        is_exit: false,
                        allow_passive_exit: false,
                        direction_entropy_buy: direction_primary_buy,
                        qty,
                        entropy_limit_px: primary_limit_px,
                        lighter_limit_px: hedge_limit_px,
                        expected_edge_bps: raw_edge_bp - req_edge_bp + active_entry_bp,
                    },
                    raw_edge_bp,
                    req_edge_bp,
                    gate,
                )
            }
        }
    }

    /// Evaluate books and state machine on every tick.
    pub fn on_books_with_context(
        &mut self,
        inp: SequentialBooksInput<'_>,
        ctx: BasisMarketContext<'_>,
    ) -> SequentialAction {
        self.on_books_with_portfolio_gate(inp, ctx, SequentialEntryGate::default())
    }

    fn reconcile_core_idle_after_skip(&mut self) {
        // Clear `core.in_flight` without advancing `last_trade_*_rx_ms` if no order actually left.
        // Calling `reconcile_positions` with `0, 0` rx_ms preserves `last_trade_*_rx_ms` via `.max()`.
        self.core
            .reconcile_positions(self.inv_entropy, self.inv_lighter, 0, 0, 0);
    }

    fn push_shortfall_and_idle(
        &mut self,
        inp: ShortfallComputeInput,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        now_ms: u64,
    ) {
        self.is_records
            .push(ImplementationShortfallRecord::compute(inp));
        self.state = SequentialState::Idle;
        self.reconcile_positions(
            self.inv_entropy,
            self.inv_lighter,
            entropy_book.receipt_ms,
            lighter_book.receipt_ms,
            now_ms,
        );
    }

    /// Confirm Leg 1 fill or terminal outcome. ONLY when `filled_qty > 0` does `SequentialBounded`
    /// quantize and dispatch Leg 2 (`Lighter` Core `0/0` by default).
    pub fn on_leg1_terminal(
        &mut self,
        inp: SequentialLegTerminalInput<'_>,
    ) -> Result<SequentialAction> {
        let pending = match &self.state {
            SequentialState::Leg1InFlight(p) => {
                ensure!(
                    p.client_id == inp.client_id,
                    "Leg1 terminal client_id mismatch: got {}, expected {}",
                    inp.client_id,
                    p.client_id
                );
                p.clone()
            }
            other => bail!("on_leg1_terminal called in unexpected state {other:?}"),
        };

        let _mono = self.next_mono(inp.mono_ns);
        let actual_leg1_px = inp.avg_fill_px.max(Decimal::ZERO);
        let fill_px = if actual_leg1_px > Decimal::ZERO {
            actual_leg1_px
        } else {
            pending.limit_price
        };
        let _ = inp.status_label;
        self.settle_oms_order_terminal(OmsTerminalSettleInput {
            leg: pending.leg,
            client_id: inp.client_id,
            trade_id: format!("l1-{}-{}", pending.intent_id, inp.client_id),
            venue_order_id: inp.venue_order_id,
            is_buy: pending.first_leg_is_buy,
            filled_qty: inp.filled_qty,
            fill_px,
            fee_usd: inp.fee_usd,
            mono_ns: self.last_monotonic_ns,
        });
        if inp.filled_qty > Decimal::ZERO {
            let sign = if pending.first_leg_is_buy {
                Decimal::ONE
            } else {
                -Decimal::ONE
            };
            match pending.leg {
                SequentialLeg::Entropy => self.inv_entropy += sign * inp.filled_qty,
                SequentialLeg::Lighter => self.inv_lighter += sign * inp.filled_qty,
            }
        }

        if inp.filled_qty <= Decimal::ZERO {
            if pending.is_exit && pending.time_in_force.is_post_only() {
                self.record_passive_exit_cooldown(inp.now_ms);
            }
            self.counters.leg1_unfilled += 1;
            self.push_shortfall_and_idle(
                ShortfallComputeInput {
                    intent_id: pending.intent_id,
                    ts_ms: inp.now_ms,
                    first_leg: pending.leg,
                    direction_entropy_buy: pending.direction_entropy_buy,
                    first_leg_is_buy: pending.first_leg_is_buy,
                    target_qty: pending.requested_qty,
                    filled_leg1_qty: Decimal::ZERO,
                    filled_leg2_qty: Decimal::ZERO,
                    unwind_qty: Decimal::ZERO,
                    decision_leg1_px: pending.decision_leg1_px,
                    arrival_leg1_px: pending.limit_price,
                    fill_leg1_px: Decimal::ZERO,
                    decision_leg2_px: pending.decision_leg2_px,
                    fill_leg2_px: Decimal::ZERO,
                    unwind_px: Decimal::ZERO,
                    expected_edge_bps: pending.expected_edge_bps,
                    explicit_fees_usd: inp.fee_usd.max(0.0),
                    funding_net_bps: 0.0,
                    outcome: ShortfallOutcome::Leg1Unfilled,
                },
                inp.entropy_book,
                inp.lighter_book,
                inp.now_ms,
            );
            return Ok(SequentialAction::Hold {
                reason: "leg1_unfilled",
            });
        }

        // Leg 1 filled > 0: quantize confirmed fill qty onto Leg 2 and dispatch Leg 2.
        self.counters.leg1_fills += 1;
        let leg2 = pending.leg.other();
        let leg2_is_buy = !pending.first_leg_is_buy;
        let q2 = self
            .constraints
            .quantize_leg_qty(leg2, inp.filled_qty)
            .unwrap_or(Decimal::ZERO);

        if q2 <= Decimal::ZERO {
            // Confirmed Leg 1 fill is below Leg 2 minimum step: route directly to orphan unwind.
            return self.enter_orphan_state(OrphanStateEntry {
                now_ms: inp.now_ms,
                orphan_since_ms: inp.now_ms,
                mono_ns: inp.mono_ns,
                intent_id: pending.intent_id,
                orphan_leg: if pending.is_exit { leg2 } else { pending.leg },
                orphan_is_buy: pending.first_leg_is_buy,
                direction_entropy_buy: pending.direction_entropy_buy,
                orphan_qty: inp.filled_qty,
                attribution: OrphanAttribution::new(
                    pending.leg,
                    pending.first_leg_is_buy,
                    inp.filled_qty,
                    Decimal::ZERO,
                    Decimal::ZERO,
                ),
                leg1_avg_px: actual_leg1_px,
                leg1_limit_px: pending.limit_price,
                leg1_passive: pending.time_in_force.is_post_only(),
                accumulated_fee_usd: inp.fee_usd,
                decision_leg1_px: pending.decision_leg1_px,
                decision_leg2_px: pending.decision_leg2_px,
                expected_edge_bps: pending.expected_edge_bps,
                is_exit_orphan: pending.is_exit,
                entropy_book: inp.entropy_book,
                lighter_book: inp.lighter_book,
                daily_loss: inp.daily_loss,
            });
        }
        let leg2_touch = {
            let b2 = Self::book_for(leg2, inp.entropy_book, inp.lighter_book);
            if leg2_is_buy { b2.ask_px } else { b2.bid_px }
        };
        let slip = self.config.slippage_bps / 10_000.0;
        let slip_dec = Decimal::from_f64_retain(slip).unwrap_or(Decimal::ZERO);
        let raw_leg2_px = if leg2_is_buy {
            (leg2_touch * (Decimal::ONE + slip_dec)).max(pending.paired_leg2_limit_px)
        } else {
            (leg2_touch * (Decimal::ONE - slip_dec)).min(pending.paired_leg2_limit_px)
        };
        let leg2_limit_px = self.quantize_leg_limit_price(leg2, raw_leg2_px, leg2_is_buy)?;

        // Leg 2 hedges an already-committed Leg 1 fill -> EmergencyHedge (or ReduceOnlyExit on exit)
        // so it is NEVER trapped behind entry caps and leaves an unhedged leg!
        let intent_kind = if pending.is_exit {
            ExecutionIntentKind::ReduceOnlyExit
        } else {
            ExecutionIntentKind::EmergencyHedge
        };
        let budget_class = if pending.is_exit {
            OrderIntentClass::ReduceOnlyExit
        } else {
            OrderIntentClass::EmergencyHedge
        };
        let _ = self.evaluate_risk_gate(
            intent_kind,
            MonotonicNs(self.last_monotonic_ns),
            0.0,
            inp.daily_loss,
            true,
        );

        let (_, leg2_client_id) = self.next_intent_and_client_id(leg2);
        let oms_side2 = if leg2_is_buy {
            OmsSide::Buy
        } else {
            OmsSide::Sell
        };
        let mut trace2 = LatencyTrace::new();
        trace2.set_strategy_decision(MonotonicNs(self.last_monotonic_ns));
        self.oms.submit_create(OmsCreateRequest {
            client_id: leg2_client_id.clone(),
            venue_id: self.venue_id_for(leg2),
            market_id: self.market_id_for(leg2),
            side: oms_side2,
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: pending.is_exit,
            price: leg2_limit_px,
            qty: q2,
            trace: trace2,
        })?;
        let _ = self.try_admit_and_record_leg_tx(
            leg2,
            inp.now_ms,
            budget_class,
            LighterTxType::CreateOrder,
        );

        self.state = SequentialState::Leg2HedgeInFlight(Leg2Pending {
            intent_id: pending.intent_id.clone(),
            leg1: pending.leg,
            leg2,
            leg2_client_id: leg2_client_id.clone(),
            is_entry: pending.is_entry,
            is_exit: pending.is_exit,
            direction_entropy_buy: pending.direction_entropy_buy,
            leg1_is_buy: pending.first_leg_is_buy,
            leg1_filled_qty: inp.filled_qty,
            leg1_avg_px: actual_leg1_px,
            leg1_limit_px: pending.limit_price,
            leg1_passive: pending.time_in_force.is_post_only(),
            leg1_fee_usd: inp.fee_usd.max(0.0),
            leg2_target_qty: q2,
            leg2_is_buy,
            leg2_limit_px,
            decision_leg1_px: pending.decision_leg1_px,
            decision_leg2_px: pending.decision_leg2_px,
            expected_edge_bps: pending.expected_edge_bps,
            leg1_filled_at_ms: inp.now_ms,
            leg2_dispatched_at_ms: inp.now_ms,
        });
        self.counters.leg2_dispatched += 1;

        Ok(SequentialAction::DispatchLeg2 {
            intent_id: pending.intent_id,
            leg: leg2,
            client_id: leg2_client_id,
            is_buy: leg2_is_buy,
            qty: q2,
            limit_price: leg2_limit_px,
            is_entry: pending.is_entry,
            is_exit: pending.is_exit,
            reduce_only: pending.is_exit,
        })
    }

    /// Confirm Leg 2 fill or terminal outcome. If unhedged Leg 1 residual remains, transitions to
    /// `OrphanUnwindActive` for `100 ms` bounded protective unwind.
    pub fn on_leg2_terminal(
        &mut self,
        inp: SequentialLegTerminalInput<'_>,
    ) -> Result<SequentialAction> {
        let pending = match &self.state {
            SequentialState::Leg2HedgeInFlight(p) => {
                ensure!(
                    p.leg2_client_id == inp.client_id,
                    "Leg2 terminal client_id mismatch: got {}, expected {}",
                    inp.client_id,
                    p.leg2_client_id
                );
                p.clone()
            }
            other => bail!("on_leg2_terminal called in unexpected state {other:?}"),
        };

        let _mono = self.next_mono(inp.mono_ns);
        let actual_fill_px = inp.avg_fill_px.max(Decimal::ZERO);
        let effective_fill_px = if actual_fill_px > Decimal::ZERO {
            actual_fill_px
        } else {
            pending.leg2_limit_px
        };
        let _ = inp.status_label;
        self.settle_oms_order_terminal(OmsTerminalSettleInput {
            leg: pending.leg2,
            client_id: inp.client_id,
            trade_id: format!("l2-{}-{}", pending.intent_id, inp.client_id),
            venue_order_id: inp.venue_order_id,
            is_buy: pending.leg2_is_buy,
            filled_qty: inp.filled_qty,
            fill_px: effective_fill_px,
            fee_usd: inp.fee_usd,
            mono_ns: self.last_monotonic_ns,
        });
        if inp.filled_qty > Decimal::ZERO {
            let sign = if pending.leg2_is_buy {
                Decimal::ONE
            } else {
                -Decimal::ONE
            };
            match pending.leg2 {
                SequentialLeg::Entropy => self.inv_entropy += sign * inp.filled_qty,
                SequentialLeg::Lighter => self.inv_lighter += sign * inp.filled_qty,
            }
            self.counters.leg2_fills += 1;
        }

        let residual_qty = (pending.leg1_filled_qty - inp.filled_qty).max(Decimal::ZERO);
        let step_tol = self
            .constraints
            .entropy_step_size()
            .min(self.constraints.lighter_step_size())
            * Decimal::new(5, 1);

        if residual_qty <= step_tol {
            self.push_shortfall_and_idle(
                ShortfallComputeInput {
                    intent_id: pending.intent_id,
                    ts_ms: inp.now_ms,
                    first_leg: pending.leg1,
                    direction_entropy_buy: pending.direction_entropy_buy,
                    first_leg_is_buy: pending.leg1_is_buy,
                    target_qty: pending.leg1_filled_qty,
                    filled_leg1_qty: pending.leg1_filled_qty,
                    filled_leg2_qty: inp.filled_qty,
                    unwind_qty: Decimal::ZERO,
                    decision_leg1_px: pending.decision_leg1_px,
                    arrival_leg1_px: if pending.leg1_passive
                        && pending.leg1_limit_px > Decimal::ZERO
                    {
                        pending.leg1_limit_px
                    } else {
                        pending.decision_leg1_px
                    },
                    fill_leg1_px: pending.leg1_avg_px,
                    decision_leg2_px: pending.decision_leg2_px,
                    fill_leg2_px: actual_fill_px,
                    unwind_px: Decimal::ZERO,
                    expected_edge_bps: pending.expected_edge_bps,
                    explicit_fees_usd: pending.leg1_fee_usd + inp.fee_usd.max(0.0),
                    funding_net_bps: 0.0,
                    outcome: if (pending.leg1_filled_qty > Decimal::ZERO
                        && pending.leg1_avg_px <= Decimal::ZERO)
                        || (inp.filled_qty > Decimal::ZERO && actual_fill_px <= Decimal::ZERO)
                    {
                        ShortfallOutcome::PairedFillUnverified
                    } else {
                        ShortfallOutcome::PairedFilled
                    },
                },
                inp.entropy_book,
                inp.lighter_book,
                inp.now_ms,
            );
            return Ok(SequentialAction::Hold {
                reason: "paired_complete",
            });
        }

        let (orphan_leg, orphan_is_buy) = if pending.is_exit {
            (pending.leg2, !pending.leg2_is_buy)
        } else {
            (pending.leg1, pending.leg1_is_buy)
        };
        self.enter_orphan_state(OrphanStateEntry {
            now_ms: inp.now_ms,
            orphan_since_ms: pending.leg1_filled_at_ms,
            mono_ns: inp.mono_ns,
            intent_id: pending.intent_id,
            orphan_leg,
            orphan_is_buy,
            direction_entropy_buy: pending.direction_entropy_buy,
            orphan_qty: residual_qty,
            attribution: OrphanAttribution::new(
                pending.leg1,
                pending.leg1_is_buy,
                pending.leg1_filled_qty,
                inp.filled_qty,
                inp.avg_fill_px,
            ),
            leg1_avg_px: pending.leg1_avg_px,
            leg1_limit_px: pending.leg1_limit_px,
            leg1_passive: pending.leg1_passive,
            accumulated_fee_usd: pending.leg1_fee_usd + inp.fee_usd.max(0.0),
            decision_leg1_px: pending.decision_leg1_px,
            decision_leg2_px: pending.decision_leg2_px,
            expected_edge_bps: pending.expected_edge_bps,
            is_exit_orphan: pending.is_exit,
            entropy_book: inp.entropy_book,
            lighter_book: inp.lighter_book,
            daily_loss: inp.daily_loss,
        })
    }

    fn enter_orphan_state(&mut self, entry: OrphanStateEntry<'_>) -> Result<SequentialAction> {
        let OrphanStateEntry {
            now_ms,
            orphan_since_ms,
            mono_ns,
            intent_id,
            orphan_leg,
            orphan_is_buy,
            direction_entropy_buy,
            orphan_qty,
            attribution,
            leg1_avg_px,
            leg1_limit_px,
            leg1_passive,
            accumulated_fee_usd,
            decision_leg1_px,
            decision_leg2_px,
            expected_edge_bps,
            is_exit_orphan,
            entropy_book,
            lighter_book,
            daily_loss,
        } = entry;
        self.counters.orphan_events += 1;
        self.state = SequentialState::OrphanUnwindActive(OrphanPending {
            intent_id,
            orphan_leg,
            orphan_is_buy,
            direction_entropy_buy,
            orphan_qty,
            attribution,
            leg1_avg_px,
            leg1_limit_px,
            leg1_passive,
            leg1_fee_usd: accumulated_fee_usd,
            decision_leg1_px,
            decision_leg2_px,
            expected_edge_bps,
            orphan_since_ms,
            last_attempt_ms: None,
            retries: 0,
            active_unwind_client_id: None,
            active_unwind_leg: None,
            active_unwind_limit_px: None,
            is_exit_orphan,
        });
        let mono = self.next_mono(mono_ns);
        Ok(
            self.evaluate_active_orphan_unwind(
                now_ms,
                mono,
                entropy_book,
                lighter_book,
                daily_loss,
            ),
        )
    }

    fn evaluate_active_orphan_unwind(
        &mut self,
        now_ms: u64,
        mono_ns: MonotonicNs,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        daily_loss: &DailyLossGuard,
    ) -> SequentialAction {
        let mut pending = match &self.state {
            SequentialState::OrphanUnwindActive(p) => p.clone(),
            _ => {
                return SequentialAction::Hold {
                    reason: "not_orphan",
                };
            }
        };
        if pending.active_unwind_client_id.is_some() {
            return SequentialAction::Hold {
                reason: "awaiting_orphan_unwind_fill",
            };
        }
        if pending.retries >= self.config.orphan_unwind.max_retries {
            return SequentialAction::HaltAndFlatten {
                net_delta_base: (self.inv_entropy + self.inv_lighter)
                    .to_f64()
                    .unwrap_or(0.0),
                elapsed_ms: now_ms.saturating_sub(pending.orphan_since_ms),
                reason: "orphan_unwind_max_retries_exceeded".to_owned(),
            };
        }

        let elapsed_ms = now_ms.saturating_sub(pending.orphan_since_ms);
        let first_book = Self::book_for(pending.orphan_leg, entropy_book, lighter_book);
        let hedge_leg = pending.orphan_leg.other();
        let hedge_book = Self::book_for(hedge_leg, entropy_book, lighter_book);
        let hedge_touch_px = if pending.orphan_is_buy {
            hedge_book.bid_px
        } else {
            hedge_book.ask_px
        };

        // Exit orphans MUST flatten the surviving non-closed leg with reduce_only=true (never re-open).
        let (
            target_leg,
            is_buy,
            raw_qty,
            raw_limit_px,
            time_in_force,
            passive_post_only_qty,
            passive_limit_price,
            reduce_only,
            is_abort_flatten,
            reason,
        ) = if pending.is_exit_orphan {
            let flatten_is_buy = !pending.orphan_is_buy;
            let touch = if flatten_is_buy {
                first_book.ask_px
            } else {
                first_book.bid_px
            };
            let slip = self.config.orphan_unwind.flatten_slippage_bps / 10_000.0;
            let slip_dec = Decimal::from_f64_retain(slip).unwrap_or(Decimal::ZERO);
            let px = if flatten_is_buy {
                touch * (Decimal::ONE + slip_dec)
            } else {
                touch * (Decimal::ONE - slip_dec)
            };
            (
                pending.orphan_leg,
                flatten_is_buy,
                pending.orphan_qty,
                px,
                OmsTimeInForce::Ioc,
                Decimal::ZERO,
                None,
                true,
                true,
                "exit_leg2_miss_flatten_surviving_leg".to_owned(),
            )
        } else {
            let oneleg_cfg = self.config.orphan_unwind.to_oneleg_config();
            // Use the first order's worst execution price for risk evaluation while keeping
            // unreported VWAP unknown in shortfall telemetry.
            let first_leg_fill_px = if pending.leg1_avg_px > Decimal::ZERO {
                pending.leg1_avg_px
            } else {
                pending.leg1_limit_px
            };
            let roundtrip_fee_bps = if pending.leg1_passive {
                self.config.passive_leg1_roundtrip_fee_bps()
            } else {
                self.config.total_roundtrip_fee_bps()
            };
            let decision = evaluate_oneleg_recovery(
                &oneleg_cfg,
                &OneLegRecoveryInput {
                    first_leg_venue: pending.orphan_leg.to_oneleg_venue(),
                    first_leg_is_buy: pending.orphan_is_buy,
                    first_leg_fill_px,
                    first_leg_current_bid: first_book.bid_px,
                    first_leg_current_ask: first_book.ask_px,
                    hedge_venue_touch_px: hedge_touch_px,
                    roundtrip_fee_bps,
                    elapsed_ms: i64::try_from(elapsed_ms).unwrap_or(i64::MAX),
                },
            );

            // Wait up to `unwind_delay_ms` ONLY when the bounded hedge decision hasn't already aborted
            // on adverse move / expired window, and hasn't crossed `unwind_delay_ms` yet.
            let abort_immediate = matches!(
                decision,
                OneLegRecoveryDecision::AbortAndFlattenFirstLeg { .. }
            );
            if !abort_immediate && elapsed_ms < self.config.orphan_unwind.unwind_delay_ms {
                return SequentialAction::Hold {
                    reason: "orphan_unwind_delay_waiting",
                };
            }

            match decision {
                OneLegRecoveryDecision::PlaceBoundedHedge {
                    hedge_venue,
                    hedge_is_buy,
                    hedge_limit_px,
                    ..
                } => {
                    let leg = SequentialLeg::from_oneleg_venue(hedge_venue);
                    let h_book = Self::book_for(leg, entropy_book, lighter_book);
                    let (eff_qty, eff_px, tif, passive_q_report, passive_px_report) = self
                        .plan_track02_hybrid_orphan_slice(
                            leg,
                            h_book,
                            hedge_is_buy,
                            pending.orphan_qty,
                            hedge_limit_px,
                            elapsed_ms,
                        );
                    (
                        leg,
                        hedge_is_buy,
                        eff_qty,
                        eff_px,
                        tif,
                        passive_q_report,
                        passive_px_report,
                        false,
                        false,
                        "bounded_orphan_hedge".to_owned(),
                    )
                }
                OneLegRecoveryDecision::AbortAndFlattenFirstLeg {
                    first_leg_venue,
                    flatten_is_buy,
                    flatten_limit_px,
                    reason,
                    ..
                } => {
                    let leg = SequentialLeg::from_oneleg_venue(first_leg_venue);
                    (
                        leg,
                        flatten_is_buy,
                        pending.orphan_qty,
                        flatten_limit_px,
                        OmsTimeInForce::Ioc,
                        Decimal::ZERO,
                        None,
                        true,
                        true,
                        reason,
                    )
                }
            }
        };

        let qty = match self.constraints.quantize_leg_qty(target_leg, raw_qty) {
            Ok(q) if q > Decimal::ZERO => q,
            _ => {
                return SequentialAction::HaltAndFlatten {
                    net_delta_base: (self.inv_entropy + self.inv_lighter)
                        .to_f64()
                        .unwrap_or(0.0),
                    elapsed_ms,
                    reason: "orphan_qty_below_min_step".to_owned(),
                };
            }
        };
        let limit_px = match self.quantize_leg_limit_price(target_leg, raw_limit_px, is_buy) {
            Ok(px) => px,
            Err(_) => {
                return SequentialAction::HaltAndFlatten {
                    net_delta_base: (self.inv_entropy + self.inv_lighter)
                        .to_f64()
                        .unwrap_or(0.0),
                    elapsed_ms,
                    reason: "invalid_orphan_unwind_px".to_owned(),
                };
            }
        };

        let intent_kind = if reduce_only {
            ExecutionIntentKind::ReduceOnlyExit
        } else {
            ExecutionIntentKind::EmergencyHedge
        };
        let budget_class = if reduce_only {
            OrderIntentClass::ReduceOnlyExit
        } else {
            OrderIntentClass::EmergencyHedge
        };
        let _ = self.evaluate_risk_gate(intent_kind, mono_ns, 0.0, daily_loss, true);

        let (_, client_id) = self.next_intent_and_client_id(target_leg);
        let oms_side = if is_buy { OmsSide::Buy } else { OmsSide::Sell };
        let mut trace = LatencyTrace::new();
        trace.set_strategy_decision(mono_ns);
        if self
            .oms
            .submit_create(OmsCreateRequest {
                client_id: client_id.clone(),
                venue_id: self.venue_id_for(target_leg),
                market_id: self.market_id_for(target_leg),
                side: oms_side,
                time_in_force,
                reduce_only,
                price: limit_px,
                qty,
                trace,
            })
            .is_err()
        {
            return SequentialAction::HaltAndFlatten {
                net_delta_base: (self.inv_entropy + self.inv_lighter)
                    .to_f64()
                    .unwrap_or(0.0),
                elapsed_ms,
                reason: "orphan_oms_submit_failed".to_owned(),
            };
        }
        let _ = self.try_admit_and_record_leg_tx(
            target_leg,
            now_ms,
            budget_class,
            LighterTxType::CreateOrder,
        );

        pending.last_attempt_ms = Some(now_ms);
        if !time_in_force.is_post_only() {
            pending.retries = pending.retries.saturating_add(1);
        }
        pending.active_unwind_client_id = Some(client_id.clone());
        pending.active_unwind_leg = Some(target_leg);
        pending.active_unwind_limit_px = Some(limit_px);
        let intent_id = pending.intent_id.clone();
        self.state = SequentialState::OrphanUnwindActive(pending);

        self.counters.orphan_unwinds_dispatched += 1;
        if is_abort_flatten {
            self.counters.orphan_abort_flattens += 1;
        } else {
            self.counters.orphan_bounded_hedges += 1;
        }

        SequentialAction::DispatchOrphanUnwind {
            intent_id,
            leg: target_leg,
            client_id,
            is_buy,
            qty,
            limit_price: limit_px,
            time_in_force,
            passive_post_only_qty,
            passive_limit_price,
            reduce_only,
            is_abort_flatten,
            reason,
        }
    }

    pub fn session_start_journal_record(
        &self,
        session_epoch: u16,
        journal_ns: u64,
    ) -> ExecutionJournalRecord {
        ExecutionJournalRecord::SessionStart {
            session_epoch,
            venue: format!(
                "{}_x_{}",
                self.venue_name_for(SequentialLeg::Entropy),
                self.venue_name_for(SequentialLeg::Lighter)
            ),
            track: "sequential_basis".to_owned(),
            symbol: format!("{}/{}", self.config.hl_coin, self.config.lighter_symbol),
            journal_ns: JournalNs(journal_ns),
            context: Some(TurnoverSessionContext {
                network: self.config.network.clone(),
                arcus_symbol: self.config.hl_coin.clone(),
                lighter_rh_market_id: self.config.lighter_market_id,
                dry_run: self.config.dry_run,
                live_enabled: self.config.live_enabled,
            }),
        }
    }

    pub fn position_audit(&self) -> TurnoverPositionAudit {
        TurnoverPositionAudit {
            arc_pos: Some(self.inv_entropy.to_string()),
            rh_pos: Some(self.inv_lighter.to_string()),
            open_orders_arcus: Some(self.oms.active_order_count()),
            open_orders_rh: Some(self.oms.fill_coverage_pending_count()),
        }
    }
}

#[cfg(test)]
#[path = "sequential_basis_route_tests.rs"]
mod route_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daily_loss::DailyLossGuard;
    use crate::execution::journal::ExecutionJournal;
    use std::fs;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    pub(super) fn base_cfg() -> EntropyLighterConfig {
        EntropyLighterConfig {
            persist_ms: 0,
            require_reference_oracle_for_entry: false,
            session_bands: SessionBandsConfig {
                enabled: false,
                ..SessionBandsConfig::default()
            },
            ..EntropyLighterConfig::default()
        }
    }

    pub(super) fn healthy_guard() -> DailyLossGuard {
        DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap()
    }

    pub(super) fn step_b(
        eng: &mut SequentialBasisEngine,
        ms: u64,
        mono: u64,
        e: &NormalizedLegBook,
        l: &NormalizedLegBook,
        g: &DailyLossGuard,
    ) -> SequentialAction {
        eng.on_books_with_context(
            SequentialBooksInput {
                now_ms: ms,
                mono_ns: mono,
                entropy_book: e,
                lighter_book: l,
                daily_loss: g,
                reference_oracle_px: None,
            },
            BasisMarketContext::default(),
        )
    }

    pub(super) fn book(
        source_ms: u64,
        receipt_ms: u64,
        bid: &str,
        bid_sz: &str,
        ask: &str,
        ask_sz: &str,
    ) -> NormalizedLegBook {
        NormalizedLegBook::from_l1(source_ms, receipt_ms, d(bid), d(bid_sz), d(ask), d(ask_sz))
            .unwrap()
    }

    #[test]
    fn config_rejects_dynamic_leg_switching_and_missing_roundtrip_fee_gate() {
        let valid = base_cfg();
        assert!(valid.validate().is_ok());

        let mut dyn_flag = valid.clone();
        dyn_flag.dynamic_leg_switching = true;
        let err = dyn_flag.validate().unwrap_err();
        assert!(err.to_string().contains("dynamic leg switching"));

        let mut dyn_mode = valid.clone();
        dyn_mode.execution_mode = SequentialExecutionMode::DynamicLegSwitching;
        assert!(dyn_mode.validate().is_err());

        let mut no_fee_gate = valid.clone();
        no_fee_gate.enforce_roundtrip_fee_gate = false;
        let err_fee = no_fee_gate.validate().unwrap_err();
        assert!(err_fee.to_string().contains("roundtrip_fee"));
    }

    #[test]
    fn roundtrip_fee_gate_blocks_sub_hurdle_edge_and_sequential_bounded_leg1_before_leg2() {
        let mut cfg = base_cfg();
        // 4-leg fee = 0.90 + 0.90 + 0 + 0 = 1.80 bps; entry_bp = 5.0 -> req = 6.80 bps.
        cfg.entry_bp = 5.0;
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1)
                .unwrap();
        let guard = healthy_guard();

        let e_low = book(1_000, 1_000, "99.99", "5.0", "100.00", "5.0");
        let l_low = book(1_000, 1_000, "100.06", "5.0", "100.07", "5.0");
        assert_eq!(
            step_b(&mut engine, 1_000, 1_000_000, &e_low, &l_low, &guard),
            SequentialAction::Hold {
                reason: "below_entry_threshold"
            }
        );

        let e_good = book(1_010, 1_010, "99.99", "5.0", "100.00", "5.0");
        let l_good = book(1_010, 1_010, "100.15", "5.0", "100.16", "5.0");
        let (intent_id, cid1, qty1) =
            match step_b(&mut engine, 1_010, 2_000_000, &e_good, &l_good, &guard) {
                SequentialAction::DispatchLeg1 {
                    intent_id,
                    leg: SequentialLeg::Entropy,
                    client_id,
                    is_buy: true,
                    qty,
                    is_entry: true,
                    ..
                } if qty > Decimal::ZERO => (intent_id, client_id, qty),
                other => panic!("expected DispatchLeg1, got {other:?}"),
            };

        assert_eq!(
            step_b(&mut engine, 1_015, 3_000_000, &e_good, &l_good, &guard),
            SequentialAction::Hold {
                reason: "awaiting_leg1_fill"
            }
        );
        assert_eq!(engine.counters.leg2_dispatched, 0);

        let partial_q = (qty1 * d("0.5")).round_dp_with_strategy(2, RoundingStrategy::ToZero);
        let act2 = engine
            .on_leg1_terminal(SequentialLegTerminalInput {
                now_ms: 1_020,
                mono_ns: 4_000_000,
                client_id: &cid1,
                venue_order_id: Some("hl-oid-1"),
                filled_qty: partial_q,
                avg_fill_px: d("100.00"),
                fee_usd: 0.02,
                status_label: "filled",
                entropy_book: &e_good,
                lighter_book: &l_good,
                daily_loss: &guard,
            })
            .unwrap();
        let cid2 = match act2 {
            SequentialAction::DispatchLeg2 {
                intent_id: id2,
                leg: SequentialLeg::Lighter,
                client_id,
                is_buy: false,
                qty,
                ..
            } if id2 == intent_id && qty == partial_q => client_id,
            other => panic!("expected DispatchLeg2, got {other:?}"),
        };
        let done = engine
            .on_leg2_terminal(SequentialLegTerminalInput {
                now_ms: 1_025,
                mono_ns: 5_000_000,
                client_id: &cid2,
                venue_order_id: Some("lt-oid-1"),
                filled_qty: partial_q,
                avg_fill_px: d("100.15"),
                fee_usd: 0.0,
                status_label: "filled",
                entropy_book: &e_good,
                lighter_book: &l_good,
                daily_loss: &guard,
            })
            .unwrap();
        assert_eq!(
            done,
            SequentialAction::Hold {
                reason: "paired_complete"
            }
        );
        assert!(
            engine.inv_entropy() == partial_q
                && engine.inv_lighter() == -partial_q
                && engine.oms().total_reserved_qty(None, None) == Decimal::ZERO
        );
        let records = engine.drain_is_records();
        assert!(
            records.len() == 1
                && records[0].outcome == ShortfallOutcome::PairedFilled
                && records[0].filled_leg1_qty == partial_q
                && records[0].filled_leg2_qty == partial_q
        );
    }

    #[test]
    fn orphan_100ms_bounded_protective_unwind_flattens_on_miss_and_logs_is() {
        let mut cfg = base_cfg();
        cfg.orphan_unwind.unwind_delay_ms = 100;
        cfg.orphan_unwind.max_recovery_window_ms = 105;
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1)
                .unwrap();
        let guard = healthy_guard();

        let e_good = book(1_000, 1_000, "99.99", "5.0", "100.00", "5.0");
        let l_good = book(1_000, 1_000, "100.20", "5.0", "100.21", "5.0");
        let act1 = engine.on_books_with_context(
            SequentialBooksInput {
                now_ms: 1_000,
                mono_ns: 1_000_000,
                entropy_book: &e_good,
                lighter_book: &l_good,
                daily_loss: &guard,
                reference_oracle_px: None,
            },
            BasisMarketContext::default(),
        );
        let (cid1, qty1) = match act1 {
            SequentialAction::DispatchLeg1 { client_id, qty, .. } => (client_id, qty),
            other => panic!("expected DispatchLeg1, got {other:?}"),
        };

        // Leg 1 fills at 100.00; Leg 2 dispatches and misses (0 filled)!
        let act2 = engine
            .on_leg1_terminal(SequentialLegTerminalInput {
                now_ms: 1_010,
                mono_ns: 2_000_000,
                client_id: &cid1,
                venue_order_id: Some("hl-1"),
                filled_qty: qty1,
                avg_fill_px: d("100.00"),
                fee_usd: 0.01,
                status_label: "filled",
                entropy_book: &e_good,
                lighter_book: &l_good,
                daily_loss: &guard,
            })
            .unwrap();
        let cid2 = match act2 {
            SequentialAction::DispatchLeg2 { client_id, .. } => client_id,
            other => panic!("expected DispatchLeg2, got {other:?}"),
        };

        // Leg 2 misses; hedge touch is still favorable at t=1015ms (<100ms delay), so waits.
        let uw_wait = engine
            .on_leg2_terminal(SequentialLegTerminalInput {
                now_ms: 1_015,
                mono_ns: 3_000_000,
                client_id: &cid2,
                venue_order_id: Some("lt-1"),
                filled_qty: Decimal::ZERO,
                avg_fill_px: Decimal::ZERO,
                fee_usd: 0.0,
                status_label: "canceled",
                entropy_book: &e_good,
                lighter_book: &l_good,
                daily_loss: &guard,
            })
            .unwrap();
        assert_eq!(
            uw_wait,
            SequentialAction::Hold {
                reason: "orphan_unwind_delay_waiting"
            }
        );

        let e_later = book(1_120, 1_120, "99.96", "5.0", "99.98", "5.0");
        let l_later = book(1_120, 1_120, "100.00", "5.0", "100.02", "5.0");
        let uw_cid = match step_b(&mut engine, 1_120, 4_000_000, &e_later, &l_later, &guard) {
            SequentialAction::DispatchOrphanUnwind {
                leg: SequentialLeg::Entropy,
                client_id,
                is_buy: false,
                qty,
                reduce_only: true,
                is_abort_flatten: true,
                ..
            } if qty == qty1 => client_id,
            other => panic!("expected DispatchOrphanUnwind, got {other:?}"),
        };
        let resolved = engine
            .on_orphan_unwind_terminal(SequentialLegTerminalInput {
                now_ms: 1_130,
                mono_ns: 5_000_000,
                client_id: &uw_cid,
                venue_order_id: Some("hl-uw"),
                filled_qty: qty1,
                avg_fill_px: d("99.96"),
                fee_usd: 0.01,
                status_label: "filled",
                entropy_book: &e_later,
                lighter_book: &l_later,
                daily_loss: &guard,
            })
            .unwrap();
        assert_eq!(
            resolved,
            SequentialAction::Hold {
                reason: "orphan_resolved"
            }
        );
        assert!(
            engine.inv_entropy() == Decimal::ZERO
                && engine.inv_lighter() == Decimal::ZERO
                && engine.counters.orphan_abort_flattens == 1
        );
        let is_recs = engine.drain_is_records();
        assert!(
            is_recs.len() == 1
                && is_recs[0].outcome == ShortfallOutcome::OrphanUnwound
                && is_recs[0].orphan_unwind_cost_bps > 0.0
        );
    }

    #[test]
    fn worst_case_residual_reserve_500_cap_blocks_entries_but_exempts_exits() {
        let mut cfg = base_cfg();
        cfg.clip_usd = 100.0;
        cfg.max_notional_usd = 1_000.0;
        cfg.canary_max_order_usd = 100.0;
        cfg.canary_max_total_notional_usd = 1_000.0;
        cfg.max_worst_case_residual_notional_usd = 500.0;
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1)
                .unwrap();
        let guard = healthy_guard();

        engine.reconcile_positions(d("4.60"), Decimal::ZERO, 1_000, 1_000, 1_000);
        let e_book = book(1_050, 1_050, "99.99", "5.0", "100.00", "5.0");
        let l_book = book(1_050, 1_050, "100.20", "5.0", "100.21", "5.0");
        assert!(!engine.check_residual_reserve_gate(d("0.50"), d("100.00"), &e_book, &l_book));

        engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, 1_060, 1_060, 1_060);
        engine
            .oms_mut()
            .submit_create(OmsCreateRequest {
                client_id: "external-open-order".into(),
                venue_id: VENUE_ID_ENTROPY,
                market_id: VenueMarketId(120_001),
                side: OmsSide::Buy,
                time_in_force: OmsTimeInForce::Ioc,
                reduce_only: false,
                price: d("100.00"),
                qty: d("4.80"),
                trace: LatencyTrace::new(),
            })
            .unwrap();
        let e_fresh = book(1_100, 1_100, "99.99", "5.0", "100.00", "5.0");
        let l_fresh = book(1_100, 1_100, "100.20", "5.0", "100.21", "5.0");
        assert_eq!(
            step_b(&mut engine, 1_100, 2_000_000, &e_fresh, &l_fresh, &guard),
            SequentialAction::Hold {
                reason: "residual_reserve_cap_exceeded"
            }
        );
        assert_eq!(engine.counters.residual_reserve_blocked_entries, 1);

        engine.reconcile_positions(d("1.00"), d("-1.00"), 1_150, 1_150, 1_150);
        let e_exit = book(1_200, 1_200, "100.10", "5.0", "100.11", "5.0");
        let l_exit = book(1_200, 1_200, "100.00", "5.0", "100.01", "5.0");
        assert!(matches!(
            step_b(&mut engine, 1_200, 3_000_000, &e_exit, &l_exit, &guard),
            SequentialAction::DispatchLeg1 { is_exit: true, .. }
        ));
    }

    #[test]
    fn lighter_40_per_60s_budget_and_shared_quota_backing_throttle_entries() {
        let dir = std::env::temp_dir().join(format!("seq_quota_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let mut cfg = base_cfg();
        cfg.lighter_budget.tx_type_soft_entry_cap = 40;
        cfg.lighter_budget.shared_quota_dir = Some(dir.clone());

        let mut budget_a = SequentialOrderBudget::new(&cfg).unwrap();
        let mut budget_b = SequentialOrderBudget::new(&cfg).unwrap();

        let adm = |b: &mut SequentialOrderBudget, ms, ic, tt| {
            b.admit_lighter_tx(ms, ic, tt, 1).is_allowed()
        };
        for i in 0..39 {
            assert!(adm(
                &mut budget_a,
                10_000 + i,
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::CreateOrder
            ));
            budget_a.record_lighter_tx_dispatch(10_000 + i, LighterTxType::CreateOrder, 1);
        }
        assert!(adm(
            &mut budget_b,
            10_100,
            OrderIntentClass::RiskIncreasingEntry,
            LighterTxType::CreateOrder
        ));
        budget_b.record_lighter_tx_dispatch(10_100, LighterTxType::CreateOrder, 1);
        assert!(
            !adm(
                &mut budget_b,
                10_101,
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::CreateOrder
            ),
            "41st CreateOrder must be blocked"
        );
        assert!(adm(
            &mut budget_b,
            10_102,
            OrderIntentClass::Cancel,
            LighterTxType::CancelOrder
        ));
        assert!(adm(
            &mut budget_b,
            10_102,
            OrderIntentClass::EmergencyHedge,
            LighterTxType::CreateOrder
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn growth_mode_disabled_and_corporate_action_guard_halt_entries_and_flatten() {
        let cfg = base_cfg();
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1)
                .unwrap();
        let guard = healthy_guard();
        let e_book = book(1_000, 1_000, "99.99", "5.0", "100.00", "5.0");
        let l_book = book(1_000, 1_000, "100.20", "5.0", "100.21", "5.0");

        // Disabled growthMode -> blocks new entries!
        let disabled_mkt = HlPerpMarket {
            asset_id: 120_001,
            asset: HlPerpAsset {
                name: "io:NVDA".to_owned(),
                sz_decimals: 2,
                max_leverage: 10,
                is_delisted: false,
                growth_mode: Some("disabled".to_owned()),
                deployer_fee_scale: Some("1.0".to_owned()),
            },
            collateral_token: Some(0),
            mark_price: d("100.0"),
            oracle_price: d("100.0"),
            hourly_funding: Decimal::ZERO,
            open_interest: d("1000"),
        };
        engine.update_entropy_market_policy(Some(&disabled_mkt));
        let act_gm = step_b(&mut engine, 1_000, 1_000_000, &e_book, &l_book, &guard);
        assert_eq!(
            act_gm,
            SequentialAction::Hold {
                reason: "entropy_growth_mode_or_fee_scale_blocked"
            }
        );

        // Restore growthMode=enabled, then trigger CorporateActionGuard announcement -> blocks opens,
        // and after force_flat_at_ms with inventory -> HaltAndFlatten!
        let enabled_mkt = HlPerpMarket {
            asset: HlPerpAsset {
                growth_mode: Some("enabled".to_owned()),
                ..disabled_mkt.asset.clone()
            },
            ..disabled_mkt
        };
        engine.update_entropy_market_policy(Some(&enabled_mkt));
        engine.set_corporate_action(Some(CorporateActionGuard {
            symbol: "io:NVDA".to_owned(),
            action_kind: "split".to_owned(),
            announced_at_ms: 900,
            force_flat_at_ms: 2_000,
        }));

        let act_ca_open = step_b(&mut engine, 1_500, 2_000_000, &e_book, &l_book, &guard);
        assert_eq!(
            act_ca_open,
            SequentialAction::Hold {
                reason: "corporate_action_open_halted"
            }
        );

        engine.reconcile_positions(d("1.0"), d("-1.0"), 1_900, 1_900, 1_900);
        let act_ca_flat = step_b(&mut engine, 2_100, 3_000_000, &e_book, &l_book, &guard);
        assert!(matches!(
            act_ca_flat,
            SequentialAction::HaltAndFlatten { .. }
        ));
    }

    #[test]
    fn session_bands_cover_us_rth_and_non_rth_and_journal_epoch_records() {
        let mut cfg = base_cfg();
        cfg.session_bands = SessionBandsConfig {
            enabled: true,
            us_rth: SessionBandParams {
                entry_bp: 5.0,
                exit_bp: 0.0,
                max_entry_bp: 30.0,
                slippage_bps: 8.0,
                persist_ms: None,
            },
            non_rth: SessionBandParams {
                entry_bp: 12.0,
                exit_bp: 0.5,
                max_entry_bp: 40.0,
                slippage_bps: 10.0,
                persist_ms: None,
            },
        };
        let mut engine = SequentialBasisEngine::new(
            cfg.clone(),
            SequentialLegConstraints::default(),
            120_001,
            7,
        )
        .unwrap();
        let guard = healthy_guard();

        let rth_ms: u64 = chrono::DateTime::parse_from_rfc3339("2026-01-05T15:00:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let non_rth_ms: u64 = chrono::DateTime::parse_from_rfc3339("2026-01-05T08:00:00Z")
            .unwrap()
            .timestamp_millis() as u64;

        let e_non_rth = book(non_rth_ms, non_rth_ms, "99.99", "5.0", "100.00", "5.0");
        let l_10bp = book(non_rth_ms, non_rth_ms, "100.10", "5.0", "100.11", "5.0");
        assert_eq!(
            step_b(
                &mut engine,
                non_rth_ms,
                1_000_000,
                &e_non_rth,
                &l_10bp,
                &guard
            ),
            SequentialAction::Hold {
                reason: "session_band_below_entry_threshold"
            }
        );

        let e_rth = book(rth_ms, rth_ms, "99.99", "5.0", "100.00", "5.0");
        let l_rth = book(rth_ms, rth_ms, "100.10", "5.0", "100.11", "5.0");
        assert!(matches!(
            step_b(&mut engine, rth_ms, 2_000_000, &e_rth, &l_rth, &guard),
            SequentialAction::DispatchLeg1 { .. }
        ));

        // Verify Wave 2 ExecutionJournal integration round-trips SessionStart + CleanShutdown.
        let dir = std::env::temp_dir().join(format!("seq_jrn_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let jpath = dir.join("journal.ndjson");
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let rec = engine.session_start_journal_record(journal.session_epoch(), 1_000_000);
        journal.append(&rec).unwrap();
        journal
            .append(&ExecutionJournalRecord::CleanShutdown {
                session_epoch: journal.session_epoch(),
                journal_ns: JournalNs(2_000_000),
            })
            .unwrap();
        drop(journal);
        let summary = ExecutionJournal::check_clean_restart(&jpath).unwrap();
        assert_eq!(summary.next_session_epoch, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_entry_and_exit_leg2_miss_and_rate_limit_exempt_exit_guards() {
        let mut cfg = base_cfg();
        cfg.orphan_unwind.unwind_delay_ms = 10;
        cfg.orphan_unwind.max_recovery_window_ms = 150;
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 9)
                .unwrap();
        let guard = healthy_guard();

        // 1. Entry partial Leg 2 fill (`1.0` on Entropy, only `0.4` on Lighter) -> OrphanUnwind -> flat.
        let e1 = book(1_000, 1_000, "99.99", "5.0", "100.00", "5.0");
        let l1 = book(1_000, 1_000, "100.18", "5.0", "100.19", "5.0");
        let act1 = step_b(&mut engine, 1_000, 1_000_000, &e1, &l1, &guard);
        let cid1 = match act1 {
            SequentialAction::DispatchLeg1 { client_id, .. } => client_id,
            other => panic!("expected DispatchLeg1, got {other:?}"),
        };
        let act2 = engine
            .on_leg1_terminal(SequentialLegTerminalInput {
                now_ms: 1_010,
                mono_ns: 2_000_000,
                client_id: &cid1,
                venue_order_id: Some("e1"),
                filled_qty: d("1.0"),
                avg_fill_px: d("100.00"),
                fee_usd: 0.09,
                status_label: "filled",
                entropy_book: &e1,
                lighter_book: &l1,
                daily_loss: &guard,
            })
            .unwrap();
        let cid2 = match act2 {
            SequentialAction::DispatchLeg2 { client_id, .. } => client_id,
            other => panic!("expected DispatchLeg2, got {other:?}"),
        };
        let uw_act = engine
            .on_leg2_terminal(SequentialLegTerminalInput {
                now_ms: 1_200,
                mono_ns: 3_000_000,
                client_id: &cid2,
                venue_order_id: Some("l2"),
                filled_qty: d("0.4"),
                avg_fill_px: d("100.18"),
                fee_usd: 0.0,
                status_label: "partial",
                entropy_book: &e1,
                lighter_book: &l1,
                daily_loss: &guard,
            })
            .unwrap();
        let (uw_leg, uw_cid, uw_qty) = match uw_act {
            SequentialAction::DispatchOrphanUnwind {
                leg,
                client_id,
                qty,
                ..
            } => (leg, client_id, qty),
            other => panic!("expected DispatchOrphanUnwind, got {other:?}"),
        };
        assert_eq!(uw_leg, SequentialLeg::Entropy);
        assert_eq!(uw_qty, d("0.6"));
        let res_uw = engine
            .on_orphan_unwind_terminal(SequentialLegTerminalInput {
                now_ms: 1_220,
                mono_ns: 4_000_000,
                client_id: &uw_cid,
                venue_order_id: Some("uw"),
                filled_qty: d("0.6"),
                avg_fill_px: d("99.99"),
                fee_usd: 0.05,
                status_label: "filled",
                entropy_book: &e1,
                lighter_book: &l1,
                daily_loss: &guard,
            })
            .unwrap();
        assert_eq!(
            res_uw,
            SequentialAction::Hold {
                reason: "orphan_resolved"
            }
        );
        assert_eq!(engine.inv_entropy(), d("0.4"));
        assert_eq!(engine.inv_lighter(), d("-0.4"));

        // 2. Exit Leg 2 zero fill: closing spread triggers Exit Leg 1 on Entropy (`-0.4`), then Lighter
        // Leg 2 misses (`0.0`). Must emit `reduce_only = true` flatten on surviving `Lighter` leg (NEVER Entropy).
        let e_exit = book(2_000, 2_000, "100.10", "5.0", "100.12", "5.0");
        let l_exit = book(2_000, 2_000, "100.04", "5.0", "100.06", "5.0");
        let exit1 = engine.on_books_with_context(
            SequentialBooksInput {
                now_ms: 2_000,
                mono_ns: 5_000_000,
                entropy_book: &e_exit,
                lighter_book: &l_exit,
                daily_loss: &guard,
                reference_oracle_px: None,
            },
            BasisMarketContext::default(),
        );
        let ecid1 = match exit1 {
            SequentialAction::DispatchLeg1 {
                client_id, is_exit, ..
            } if is_exit => client_id,
            other => panic!("expected exit DispatchLeg1, got {other:?}"),
        };
        let exit2 = engine
            .on_leg1_terminal(SequentialLegTerminalInput {
                now_ms: 2_010,
                mono_ns: 6_000_000,
                client_id: &ecid1,
                venue_order_id: Some("ex1"),
                filled_qty: d("0.4"),
                avg_fill_px: d("100.10"),
                fee_usd: 0.04,
                status_label: "filled",
                entropy_book: &e_exit,
                lighter_book: &l_exit,
                daily_loss: &guard,
            })
            .unwrap();
        let ecid2 = match exit2 {
            SequentialAction::DispatchLeg2 {
                client_id,
                is_exit,
                leg,
                ..
            } if is_exit => {
                assert_eq!(leg, SequentialLeg::Lighter);
                client_id
            }
            other => panic!("expected exit DispatchLeg2, got {other:?}"),
        };
        let exit_uw = engine
            .on_leg2_terminal(SequentialLegTerminalInput {
                now_ms: 2_020,
                mono_ns: 7_000_000,
                client_id: &ecid2,
                venue_order_id: None,
                filled_qty: Decimal::ZERO,
                avg_fill_px: Decimal::ZERO,
                fee_usd: 0.0,
                status_label: "canceled",
                entropy_book: &e_exit,
                lighter_book: &l_exit,
                daily_loss: &guard,
            })
            .unwrap();
        let (ex_uw_leg, ex_uw_ro, ex_uw_buy, ex_uw_cid, ex_uw_qty) = match exit_uw {
            SequentialAction::DispatchOrphanUnwind {
                leg,
                reduce_only,
                is_buy,
                client_id,
                qty,
                ..
            } => (leg, reduce_only, is_buy, client_id, qty),
            other => panic!("expected exit DispatchOrphanUnwind, got {other:?}"),
        };
        assert_eq!(ex_uw_leg, SequentialLeg::Lighter);
        assert!(ex_uw_ro);
        assert!(ex_uw_buy);
        assert_eq!(ex_uw_qty, d("0.4"));
        let _ = engine
            .on_orphan_unwind_terminal(SequentialLegTerminalInput {
                now_ms: 2_040,
                mono_ns: 8_000_000,
                client_id: &ex_uw_cid,
                venue_order_id: Some("exuw"),
                filled_qty: d("0.4"),
                avg_fill_px: d("100.06"),
                fee_usd: 0.0,
                status_label: "filled",
                entropy_book: &e_exit,
                lighter_book: &l_exit,
                daily_loss: &guard,
            })
            .unwrap();
        assert_eq!(engine.inv_entropy(), Decimal::ZERO);
        assert_eq!(engine.inv_lighter(), Decimal::ZERO);

        // 3. Inject 429 rate-limit cooldown on Lighter -> entry blocked, exempt exit still admitted!
        let _ = engine
            .budget_mut()
            .record_rate_limit(SequentialLeg::Lighter, 3_000, None);
        let e3 = book(3_100, 3_100, "99.99", "5.0", "100.00", "5.0");
        let l3 = book(3_100, 3_100, "100.18", "5.0", "100.19", "5.0");
        let blk = step_b(&mut engine, 3_100, 9_000_000, &e3, &l3, &guard);
        assert_eq!(
            blk,
            SequentialAction::Hold {
                reason: "rate_budget_blocked"
            }
        );
        // Exempt exit still dispatches cleanly during 429 entry cooldown!
        engine.reconcile_positions(d("0.5"), d("-0.5"), 3_100, 3_100, 3_100);
        let e3_exit = book(3_150, 3_150, "100.10", "5.0", "100.12", "5.0");
        let l3_exit = book(3_150, 3_150, "100.04", "5.0", "100.06", "5.0");
        assert!(matches!(
            step_b(&mut engine, 3_150, 10_000_000, &e3_exit, &l3_exit, &guard),
            SequentialAction::DispatchLeg1 {
                is_exit: true,
                reduce_only: true,
                ..
            }
        ));
    }

    #[test]
    fn session_bands_forward_to_basis_core_resets_persist_and_enforces_exit_and_slippage() {
        let mut cfg = base_cfg();
        cfg.persist_ms = 200;
        cfg.session_bands = SessionBandsConfig {
            enabled: true,
            us_rth: SessionBandParams {
                entry_bp: 5.0,
                exit_bp: 0.0,
                max_entry_bp: 30.0,
                slippage_bps: 8.0,
                persist_ms: None,
            },
            non_rth: SessionBandParams {
                entry_bp: 12.0,
                exit_bp: 2.5,
                max_entry_bp: 40.0,
                slippage_bps: 15.0,
                persist_ms: None,
            },
        };
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1)
                .unwrap();
        let guard = healthy_guard();

        let rth0: u64 = chrono::DateTime::parse_from_rfc3339("2026-01-05T15:00:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let e0 = book(rth0, rth0, "99.99", "5.0", "100.00", "5.0");
        let l0 = book(rth0, rth0, "100.10", "5.0", "100.11", "5.0");
        assert_eq!(
            step_b(&mut engine, rth0, 1_000_000, &e0, &l0, &guard),
            SequentialAction::Hold {
                reason: "persistence_arming"
            }
        );

        let non_rth_t: u64 = chrono::DateTime::parse_from_rfc3339("2026-01-05T21:05:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let e1 = book(non_rth_t, non_rth_t, "99.99", "5.0", "100.00", "5.0");
        let l1 = book(non_rth_t, non_rth_t, "100.10", "5.0", "100.11", "5.0");
        assert_eq!(
            step_b(&mut engine, non_rth_t, 2_000_000, &e1, &l1, &guard),
            SequentialAction::Hold {
                reason: "session_band_below_entry_threshold"
            }
        );
        assert_eq!(engine.counters.persist_reset_count, 1);

        let rth_next: u64 = chrono::DateTime::parse_from_rfc3339("2026-01-06T15:00:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let e2 = book(rth_next, rth_next, "99.99", "5.0", "100.00", "5.0");
        let l2 = book(rth_next, rth_next, "100.10", "5.0", "100.11", "5.0");
        assert_eq!(
            step_b(&mut engine, rth_next, 3_000_000, &e2, &l2, &guard),
            SequentialAction::Hold {
                reason: "persistence_arming"
            }
        );

        let rth_open_done: u64 = chrono::DateTime::parse_from_rfc3339("2026-01-06T20:55:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        engine.reconcile_positions(
            d("0.5"),
            d("-0.5"),
            rth_open_done,
            rth_open_done,
            rth_open_done,
        );
        let non_rth_exit_t = non_rth_t + 86_400_000;
        let e_low_exit = book(
            non_rth_exit_t,
            non_rth_exit_t,
            "100.01",
            "5.0",
            "100.02",
            "5.0",
        );
        let l_low_exit = book(
            non_rth_exit_t,
            non_rth_exit_t,
            "99.99",
            "5.0",
            "100.00",
            "5.0",
        );
        assert!(matches!(
            step_b(
                &mut engine,
                non_rth_exit_t,
                4_000_000,
                &e_low_exit,
                &l_low_exit,
                &guard
            ),
            SequentialAction::Hold { .. }
        ));
        let t_exit_ok = non_rth_exit_t + 10;
        let e_exit = book(t_exit_ok, t_exit_ok, "100.03", "5.0", "100.04", "5.0");
        let l_exit = book(t_exit_ok, t_exit_ok, "99.99", "5.0", "100.00", "5.0");
        match step_b(&mut engine, t_exit_ok, 5_000_000, &e_exit, &l_exit, &guard) {
            SequentialAction::DispatchLeg1 {
                is_exit: true,
                reduce_only: true,
                limit_price,
                ..
            } => {
                assert!(
                    limit_price <= d("99.90"),
                    "expected Non-RTH 15 bps slippage <= 99.90, got {limit_price}"
                );
            }
            other => panic!("expected Non-RTH exit DispatchLeg1, got {other:?}"),
        }
    }

    #[test]
    fn validate_accepts_trade_xyz_hip3_and_rejects_mismatched_prefix() {
        let mut xyz_cfg = base_cfg();
        xyz_cfg.hl_dex = "xyz".to_owned();
        xyz_cfg.hl_coin = "xyz:MSTR".to_owned();
        xyz_cfg.lighter_market_id = 122;
        xyz_cfg.lighter_symbol = "MSTR".to_owned();
        assert!(xyz_cfg.validate().is_ok());
        assert_eq!(xyz_cfg.to_basis_core_config().primary_venue_id, "trade_xyz");

        let mut bad_prefix = xyz_cfg.clone();
        bad_prefix.hl_coin = "io:MSTR".to_owned();
        assert!(bad_prefix.validate().is_err());

        let mut bad_dex = xyz_cfg;
        bad_dex.hl_dex = "other".to_owned();
        bad_dex.hl_coin = "other:MSTR".to_owned();
        assert!(bad_dex.validate().is_err());
    }
}

#[cfg(test)]
mod fault_injection_tests {
    use super::tests::step_b;
    use super::*;
    use crate::daily_loss::DailyLossGuard;
    use crate::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
    use crate::execution::oms::OmsFill;
    use crate::execution::types::JournalNs;
    use crate::transport::{
        PriorityLane,
        dual_exec::{
            DualDispatchOutcome, DualExecConfig, DualExecEvent, DualExecutionTransport, DualOpMeta,
            HttpFallbackExecutor, TransportMode,
        },
        http_rest::RestOutcome,
        mock_ws_server::MockWsServer,
        ws_exec::{PostOutcome, WsExecutionConfig, WsExecutionTransport, WsPostCodec, WsRpcReply},
    };
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use std::collections::VecDeque;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    };
    use tokio_tungstenite::tungstenite::Message;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new() -> Self {
            let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "aleph_seq_fault_{}_{}_{}",
                std::process::id(),
                id,
                1796134000
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn leg_term<'a>(
        now_ms: u64,
        client_id: &'a str,
        venue_order_id: Option<&'a str>,
        filled_qty: Decimal,
        avg_fill_px: Decimal,
        books: (&'a NormalizedLegBook, &'a NormalizedLegBook),
        daily_loss: &'a DailyLossGuard,
    ) -> SequentialLegTerminalInput<'a> {
        SequentialLegTerminalInput {
            now_ms,
            mono_ns: now_ms * 1_000,
            client_id,
            venue_order_id,
            filled_qty,
            avg_fill_px,
            fee_usd: 0.0,
            status_label: if filled_qty > Decimal::ZERO {
                "filled"
            } else {
                "canceled"
            },
            entropy_book: books.0,
            lighter_book: books.1,
            daily_loss,
        }
    }

    fn book(
        source_ms: u64,
        receipt_ms: u64,
        bid: &str,
        bid_sz: &str,
        ask: &str,
        ask_sz: &str,
    ) -> NormalizedLegBook {
        NormalizedLegBook::from_l1(source_ms, receipt_ms, d(bid), d(bid_sz), d(ask), d(ask_sz))
            .unwrap()
    }

    fn base_test_cfg(dir: &std::path::Path) -> EntropyLighterConfig {
        let mut cfg = EntropyLighterConfig {
            lighter_market_id: 110,
            require_reference_oracle_for_entry: false,
            clip_usd: 100.0,
            max_notional_usd: 200.0,
            canary_max_order_usd: 200.0,
            canary_max_total_notional_usd: 200.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            journal_path: dir.join("journal.ndjson"),
            daily_loss_state_path: dir.join("daily_loss.json"),
            is_telemetry_path: None,
            ..EntropyLighterConfig::default()
        };
        cfg.session_bands.enabled = false;
        cfg.orphan_unwind.max_recovery_window_ms = 105;
        cfg.lighter_budget.tx_type_soft_entry_cap = 40;
        cfg.lighter_budget.soft_entry_cap_rest = 60;
        cfg
    }

    #[derive(Debug, Clone)]
    enum SeqExecOp {
        Place { client_id: String, lane0: bool },
        Cancel { client_id: String },
    }

    impl DualOpMeta for SeqExecOp {
        fn lane(&self) -> PriorityLane {
            match self {
                Self::Place { lane0: true, .. } | Self::Cancel { .. } => PriorityLane::Lane0High,
                Self::Place { lane0: false, .. } => PriorityLane::Lane1Normal,
            }
        }

        fn is_idempotent_fallback_safe(&self) -> bool {
            matches!(self, Self::Cancel { .. })
        }

        fn client_id(&self) -> Option<&str> {
            match self {
                Self::Place { client_id, .. } | Self::Cancel { client_id } => {
                    Some(client_id.as_str())
                }
            }
        }
    }

    #[derive(Debug, Default, Clone, Copy)]
    struct SeqWsCodec;

    impl WsPostCodec<SeqExecOp> for SeqWsCodec {
        fn encode_post(&self, id: u64, op: &SeqExecOp) -> Result<String> {
            let v = match op {
                SeqExecOp::Place { client_id, .. } => {
                    json!({"id": id, "op": "place", "cid": client_id})
                }
                SeqExecOp::Cancel { client_id } => {
                    json!({"id": id, "op": "cancel", "cid": client_id})
                }
            };
            Ok(v.to_string())
        }

        fn classify_response(&self, frame_text: &str) -> WsRpcReply {
            let Ok(v) = serde_json::from_str::<Value>(frame_text) else {
                return WsRpcReply::NonRpcFrame;
            };
            let id = v.get("id").and_then(|x| x.as_u64());
            let status = v.get("status").and_then(|x| x.as_u64()).unwrap_or(200);
            let cid = v.get("cid").and_then(|x| x.as_str()).map(str::to_owned);
            if status >= 400 {
                return WsRpcReply::Outcome {
                    id,
                    outcome: PostOutcome::Rejected {
                        status: Some(status as u16),
                        code: None,
                        message: "mock reject".to_owned(),
                        effect: crate::transport::RejectEffect::OriginalSurvives,
                    },
                };
            }
            WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Confirmed200 {
                    order_id: v.get("oid").and_then(|x| x.as_str()).map(str::to_owned),
                    client_id: cid,
                    status: "OK".to_owned(),
                },
            }
        }

        fn is_place_for(&self, op: &SeqExecOp, client_id: &str) -> bool {
            matches!(op, SeqExecOp::Place { client_id: c, .. } if c == client_id)
        }

        fn is_cancel_for<'a>(&self, op: &'a SeqExecOp) -> Option<&'a str> {
            match op {
                SeqExecOp::Cancel { client_id } => Some(client_id.as_str()),
                _ => None,
            }
        }

        fn lane_of(&self, op: &SeqExecOp) -> PriorityLane {
            op.lane()
        }

        fn client_id_of<'a>(&self, op: &'a SeqExecOp) -> Option<&'a str> {
            op.client_id()
        }
    }

    struct ScriptedHttpFallback {
        outcomes: Mutex<VecDeque<RestOutcome>>,
    }

    impl ScriptedHttpFallback {
        fn new(items: Vec<RestOutcome>) -> Self {
            Self {
                outcomes: Mutex::new(items.into_iter().collect()),
            }
        }
    }

    #[async_trait::async_trait]
    impl HttpFallbackExecutor<SeqExecOp> for ScriptedHttpFallback {
        async fn execute_http(&self, _op: &SeqExecOp, _trace: [u64; 7]) -> RestOutcome {
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| RestOutcome::Confirmed200 {
                    body: r#"{"status":"ok"}"#.to_owned(),
                })
        }
    }

    async fn wait_ws_connected(rx: &mut tokio::sync::mpsc::Receiver<DualExecEvent>) {
        while let Some(ev) = rx.recv().await {
            if matches!(ev, DualExecEvent::WsConnected { .. }) {
                break;
            }
        }
    }

    async fn wait_ws_post_status(
        rx: &mut tokio::sync::mpsc::Receiver<DualExecEvent>,
        target_cid: &str,
    ) -> String {
        while let Some(ev) = rx.recv().await {
            match ev {
                DualExecEvent::WsOutcome {
                    client_id, outcome, ..
                } if client_id.as_deref() == Some(target_cid) => {
                    return match outcome {
                        PostOutcome::Confirmed200 { .. } => "filled".to_owned(),
                        _ => "rejected".to_owned(),
                    };
                }
                DualExecEvent::WsStreamLost { .. }
                | DualExecEvent::UncertainNeedsReconcile { .. } => return "rejected".to_owned(),
                _ => {}
            }
        }
        "rejected".to_owned()
    }

    #[tokio::test]
    async fn stage2_fault_1_leg1_ws_fill_leg2_ws_drop_triggers_100ms_unwind() {
        let dir = TempTestDir::new();
        let cfg = base_test_cfg(dir.path());
        let guard = DailyLossGuard::open(
            Some(cfg.daily_loss_state_path.clone()),
            cfg.daily_loss_limit_pct,
            5_000.0,
            crate::daily_loss::utc_day_now(),
        )
        .unwrap();
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 1, 1).unwrap();

        let ent_srv = MockWsServer::start(move |_idx, mut ws| async move {
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(txt.as_str()).unwrap();
                let reply = json!({
                    "id": v["id"].as_u64().unwrap(),
                    "status": 200,
                    "cid": v["cid"],
                    "oid": "ent-oid-1"
                });
                let _ = ws.send(Message::Text(reply.to_string().into())).await;
            }
        })
        .await;
        // Lighter mock drops connection immediately upon receiving first order (simulating mid-flight WS drop).
        let ltr_srv = MockWsServer::start(move |_idx, mut ws| async move {
            let _ = ws.next().await;
            let _ = ws.close(None).await;
        })
        .await;

        let mut e_ws_cfg = WsExecutionConfig::new(ent_srv.ws_url());
        e_ws_cfg.auto_reconnect = false;
        let (e_ws, e_rx) = WsExecutionTransport::spawn(e_ws_cfg, SeqWsCodec).unwrap();
        let (e_dual, mut e_ev) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::WsPreferred),
            Some((e_ws, e_rx)),
            Arc::new(ScriptedHttpFallback::new(vec![])),
        )
        .unwrap();

        let mut l_ws_cfg = WsExecutionConfig::new(ltr_srv.ws_url());
        l_ws_cfg.auto_reconnect = false;
        let (l_ws, l_rx) = WsExecutionTransport::spawn(l_ws_cfg, SeqWsCodec).unwrap();
        let (l_dual, mut l_ev) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::WsPreferred),
            Some((l_ws, l_rx)),
            Arc::new(ScriptedHttpFallback::new(vec![RestOutcome::Rejected {
                status: 400,
                message: "ioc_rejected_fallback".to_owned(),
            }])),
        )
        .unwrap();
        wait_ws_connected(&mut e_ev).await;
        wait_ws_connected(&mut l_ev).await;

        let e_b = book(1_000, 1_000, "99.98", "10", "100.00", "10");
        let l_b = book(1_000, 1_000, "100.20", "10", "100.22", "10");
        let (cid1, qty1) = match step_b(&mut engine, 1_000, 1_000_000, &e_b, &l_b, &guard) {
            SequentialAction::DispatchLeg1 { client_id, qty, .. } => (client_id, qty),
            other => panic!("expected DispatchLeg1, got {other:?}"),
        };
        async fn sub(
            d: &DualExecutionTransport<SeqExecOp>,
            client_id: String,
            lane0: bool,
        ) -> Result<DualDispatchOutcome> {
            d.submit(SeqExecOp::Place { client_id, lane0 }, [0; 7])
                .await
        }
        assert_eq!(
            sub(&e_dual, cid1.clone(), false).await.unwrap(),
            DualDispatchOutcome::DispatchedWs
        );
        assert_eq!(wait_ws_post_status(&mut e_ev, &cid1).await, "filled");

        let (cid2, qty2) = match engine
            .on_leg1_terminal(leg_term(
                1_010,
                &cid1,
                Some("ent-oid-1"),
                qty1,
                d("100.00"),
                (&e_b, &l_b),
                &guard,
            ))
            .unwrap()
        {
            SequentialAction::DispatchLeg2 { client_id, qty, .. } => (client_id, qty),
            other => panic!("expected DispatchLeg2, got {other:?}"),
        };
        assert_eq!(
            sub(&l_dual, cid2.clone(), false).await.unwrap(),
            DualDispatchOutcome::DispatchedWs
        );
        let l2_status = wait_ws_post_status(&mut l_ev, &cid2).await;
        assert_eq!(l2_status, "rejected");

        let act2 = engine
            .on_leg2_terminal(leg_term(
                1_020,
                &cid2,
                None,
                Decimal::ZERO,
                Decimal::ZERO,
                (&e_b, &l_b),
                &guard,
            ))
            .unwrap();
        assert!(matches!(
            act2,
            SequentialAction::Hold {
                reason: "orphan_unwind_delay_waiting"
            }
        ));

        let (uw_cid, uw_qty, uw_ro) =
            match step_b(&mut engine, 1_130, 4_000_000, &e_b, &l_b, &guard) {
                SequentialAction::DispatchOrphanUnwind {
                    leg: SequentialLeg::Entropy,
                    client_id,
                    qty,
                    reduce_only,
                    ..
                } => (client_id, qty, reduce_only),
                other => panic!("expected DispatchOrphanUnwind, got {other:?}"),
            };
        assert!(uw_ro && uw_qty == qty2);
        let _ = sub(&e_dual, uw_cid.clone(), true).await.unwrap();
        assert_eq!(wait_ws_post_status(&mut e_ev, &uw_cid).await, "filled");
        let _ = engine
            .on_orphan_unwind_terminal(leg_term(
                1_140,
                &uw_cid,
                Some("ent-uw-1"),
                uw_qty,
                d("99.98"),
                (&e_b, &l_b),
                &guard,
            ))
            .unwrap();
        assert!(
            engine.inv_entropy() == Decimal::ZERO
                && engine.inv_lighter() == Decimal::ZERO
                && engine.counters.orphan_events == 1
        );

        e_dual.shutdown().await;
        l_dual.shutdown().await;
    }

    #[tokio::test]
    async fn stage2_fault_2_and_3_partial_fills_and_exit_orphan_flatten_cleanly() {
        let dir = TempTestDir::new();
        let cfg = base_test_cfg(dir.path());
        let guard = DailyLossGuard::open(
            Some(cfg.daily_loss_state_path.clone()),
            cfg.daily_loss_limit_pct,
            5_000.0,
            crate::daily_loss::utc_day_now(),
        )
        .unwrap();
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 1, 1).unwrap();

        let e_b = book(1_000, 1_000, "99.98", "10", "100.00", "10");
        let l_b = book(1_000, 1_000, "100.20", "10", "100.22", "10");
        let (cid1, qty1) = match step_b(&mut engine, 1_000, 1_000_000, &e_b, &l_b, &guard) {
            SequentialAction::DispatchLeg1 { client_id, qty, .. } => (client_id, qty),
            other => panic!("expected DispatchLeg1, got {other:?}"),
        };
        assert!(qty1 >= d("0.80"));
        let (cid2, qty2) = match engine
            .on_leg1_terminal(leg_term(
                1_010,
                &cid1,
                Some("p1"),
                d("0.60"),
                d("100.00"),
                (&e_b, &l_b),
                &guard,
            ))
            .unwrap()
        {
            SequentialAction::DispatchLeg2 { client_id, qty, .. } => (client_id, qty),
            other => panic!("expected DispatchLeg2, got {other:?}"),
        };
        assert_eq!(qty2, d("0.60"));
        let _ = engine
            .on_leg2_terminal(leg_term(
                1_020,
                &cid2,
                Some("p2"),
                d("0.25"),
                d("100.20"),
                (&e_b, &l_b),
                &guard,
            ))
            .unwrap();
        match step_b(&mut engine, 1_130, 4_000_000, &e_b, &l_b, &guard) {
            SequentialAction::DispatchOrphanUnwind {
                leg: SequentialLeg::Entropy,
                client_id: uw_cid,
                qty: uw_qty,
                reduce_only: true,
                ..
            } => {
                assert_eq!(uw_qty, d("0.35"));
                let _ = engine
                    .on_orphan_unwind_terminal(leg_term(
                        1_140,
                        &uw_cid,
                        Some("uw1"),
                        d("0.35"),
                        d("99.98"),
                        (&e_b, &l_b),
                        &guard,
                    ))
                    .unwrap();
            }
            other => panic!("expected reduce-only DispatchOrphanUnwind of 0.35, got {other:?}"),
        }
        assert!(engine.inv_entropy() == d("0.25") && engine.inv_lighter() == d("-0.25"));
        let entry = engine.is_records().last().unwrap();
        assert_eq!(
            (
                entry.filled_leg1_qty,
                entry.filled_leg2_qty,
                entry.unwind_qty
            ),
            (d("0.60"), d("0.25"), d("0.35"))
        );
        assert_eq!(
            (entry.fill_leg2_px, entry.unwind_px),
            (d("100.20"), d("99.98"))
        );
        assert!((entry.orphan_unwind_cost_bps - 2.0 * 0.35 / 0.60).abs() < 1e-9);

        let e_exit = book(2_000, 2_000, "100.12", "10", "100.14", "10");
        let l_exit = book(2_000, 2_000, "100.05", "10", "100.07", "10");
        let (ex1, ex_qty1) = match step_b(&mut engine, 2_000, 6_000_000, &e_exit, &l_exit, &guard) {
            SequentialAction::DispatchLeg1 {
                client_id,
                qty,
                is_exit: true,
                reduce_only: true,
                ..
            } => (client_id, qty),
            other => panic!("expected Exit DispatchLeg1, got {other:?}"),
        };
        assert_eq!(ex_qty1, d("0.25"));
        let ex2 = match engine
            .on_leg1_terminal(leg_term(
                2_010,
                &ex1,
                Some("ex1"),
                d("0.25"),
                d("100.12"),
                (&e_exit, &l_exit),
                &guard,
            ))
            .unwrap()
        {
            SequentialAction::DispatchLeg2 {
                client_id,
                reduce_only: true,
                ..
            } => client_id,
            other => panic!("expected Exit DispatchLeg2, got {other:?}"),
        };
        let ex_uw = engine
            .on_leg2_terminal(leg_term(
                2_020,
                &ex2,
                None,
                Decimal::ZERO,
                Decimal::ZERO,
                (&e_exit, &l_exit),
                &guard,
            ))
            .unwrap();
        match ex_uw {
            SequentialAction::DispatchOrphanUnwind {
                leg: SequentialLeg::Lighter,
                client_id: uw_cid,
                is_buy: true,
                qty: uw_qty,
                reduce_only: true,
                ..
            } => {
                assert_eq!(uw_qty, d("0.25"));
                let _ = engine
                    .on_orphan_unwind_terminal(leg_term(
                        2_030,
                        &uw_cid,
                        Some("exuw"),
                        d("0.25"),
                        d("100.07"),
                        (&e_exit, &l_exit),
                        &guard,
                    ))
                    .unwrap();
            }
            other => panic!("expected Exit Lighter reduce-only unwind, got {other:?}"),
        }
        assert_eq!(engine.inv_entropy(), Decimal::ZERO);
        assert_eq!(engine.inv_lighter(), Decimal::ZERO);
        let exit = engine.is_records().last().unwrap();
        assert_eq!(exit.first_leg, SequentialLeg::Entropy);
        assert_eq!(
            (exit.filled_leg1_qty, exit.filled_leg2_qty, exit.unwind_qty),
            (d("0.25"), d("0.25"), Decimal::ZERO)
        );
        assert_eq!(exit.fill_leg2_px, d("100.07"));
    }

    #[tokio::test]
    async fn stage2_fault_4_5_6_http_fallback_oms_idempotency_journal_rl_and_rts6_lock() {
        let dir = TempTestDir::new();
        let mut cfg = base_test_cfg(dir.path());
        cfg.daily_loss_limit_pct = 0.05;

        // Fault 4a: MockWs closes before cancel -> DualExecutionTransport falls back safely to HTTP for Lane0 cancel!
        let srv = MockWsServer::start(move |_idx, mut ws| async move {
            let _ = ws.close(None).await;
        })
        .await;
        let mut ws_cfg = WsExecutionConfig::new(srv.ws_url());
        ws_cfg.auto_reconnect = false;
        let (ws, rx) = WsExecutionTransport::spawn(ws_cfg, SeqWsCodec).unwrap();
        let (dual, mut ev_rx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::WsPreferred),
            Some((ws, rx)),
            Arc::new(ScriptedHttpFallback::new(vec![RestOutcome::Confirmed200 {
                body: r#"{"canceled":true}"#.to_owned(),
            }])),
        )
        .unwrap();
        while let Some(ev) = ev_rx.recv().await {
            if matches!(ev, DualExecEvent::WsStreamLost { .. }) {
                break;
            }
        }
        let cancel_res = dual
            .submit(
                SeqExecOp::Cancel {
                    client_id: "cxl-fallback-1".to_owned(),
                },
                [0; 7],
            )
            .await
            .unwrap();
        assert!(matches!(
            cancel_res,
            DualDispatchOutcome::ExecutedHttp(RestOutcome::Confirmed200 { .. })
        ));
        dual.shutdown().await;

        // Fault 4b: Dirty ExecutionJournal barrier fails closed on restart until reconciled!
        let mut engine =
            SequentialBasisEngine::new(cfg.clone(), SequentialLegConstraints::default(), 1, 1)
                .unwrap();
        let mut j = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
        j.append(&engine.session_start_journal_record(j.session_epoch(), 900))
            .unwrap();
        j.append(&ExecutionJournalRecord::IntentPendingCreate {
            client_id: "dirty-cid-1".to_owned(),
            venue: "entropy".to_owned(),
            market_id: 1,
            side: "buy".to_owned(),
            qty: "0.5".to_owned(),
            price: "100".to_owned(),
            journal_ns: JournalNs(1_000),
            kind: Some("sequential_ioc".to_owned()),
        })
        .unwrap();
        drop(j);
        let err = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap_err();
        assert!(err.to_string().contains("unresolved intents"));

        // Fault 4c: UnifiedOms duplicate-fill idempotency & Fault 5: 40/60s Lighter rate-limit exemption for exits!
        let open_guard = |day| {
            DailyLossGuard::open(
                Some(cfg.daily_loss_state_path.clone()),
                cfg.daily_loss_limit_pct,
                5_000.0,
                day,
            )
        };
        let guard = open_guard(crate::daily_loss::utc_day_now()).unwrap();
        engine.reconcile_positions(d("0.5"), d("-0.5"), 1_000, 1_000, 1_000);
        let fill = OmsFill {
            trade_id: "dup-trade-1".to_owned(),
            order_id: Some("ord-dup".to_owned()),
            client_id: None,
            venue_id: SequentialLeg::Entropy.venue_id(),
            market_id: crate::execution::types::VenueMarketId(1),
            side: crate::execution::oms::OmsSide::Buy,
            fill_qty: d("0.5"),
            fill_price: d("100.0"),
            fee: d("0.04"),
            timestamp_ns: 1_000,
        };
        assert!(engine.oms_mut().on_fill(fill.clone()).is_ok());
        // Replaying same trade_id does NOT double-apply!
        let _ = engine.oms_mut().on_fill(fill);

        // Exhaust all 40 Lighter Create/60s quota slots -> new entry blocked, exit STILL allowed!
        for _ in 0..40 {
            engine.budget_mut().record_lighter_tx_dispatch(
                2_000,
                crate::order_budget::LighterTxType::CreateOrder,
                1,
            );
        }
        let e_ent = book(2_010, 2_010, "99.98", "10", "100.00", "10");
        let l_ent = book(2_010, 2_010, "100.20", "10", "100.22", "10");
        assert_eq!(
            step_b(&mut engine, 2_010, 1_000_000, &e_ent, &l_ent, &guard),
            SequentialAction::Hold {
                reason: "rate_budget_blocked"
            }
        );
        assert!(engine.counters.rate_limit_blocked_entries > 0);
        let e_ext = book(2_020, 2_020, "100.12", "10", "100.14", "10");
        let l_ext = book(2_020, 2_020, "100.05", "10", "100.07", "10");
        let exit1_cid = match step_b(&mut engine, 2_020, 2_000_000, &e_ext, &l_ext, &guard) {
            SequentialAction::DispatchLeg1 {
                client_id,
                is_exit: true,
                reduce_only: true,
                ..
            } => client_id,
            other => panic!("expected exempt exit DispatchLeg1, got {other:?}"),
        };
        let exit2_cid = match engine
            .on_leg1_terminal(leg_term(
                2_025,
                &exit1_cid,
                Some("ext1"),
                d("0.5"),
                d("100.12"),
                (&e_ext, &l_ext),
                &guard,
            ))
            .unwrap()
        {
            SequentialAction::DispatchLeg2 {
                client_id,
                reduce_only: true,
                ..
            } => client_id,
            other => panic!("expected exempt exit DispatchLeg2, got {other:?}"),
        };
        let _ = engine
            .on_leg2_terminal(leg_term(
                2_028,
                &exit2_cid,
                Some("ext2"),
                d("0.5"),
                d("100.07"),
                (&e_ext, &l_ext),
                &guard,
            ))
            .unwrap();
        assert!(engine.inv_entropy() == Decimal::ZERO && engine.inv_lighter() == Decimal::ZERO);

        let mut breached = guard;
        let day = crate::daily_loss::utc_day_now();
        let _ = breached.check(4_500.0, day);
        let e_next = book(2_050, 2_050, "99.98", "10", "100.00", "10");
        let l_next = book(2_050, 2_050, "100.20", "10", "100.22", "10");
        assert_eq!(
            step_b(&mut engine, 2_050, 3_000_000, &e_next, &l_next, &breached),
            SequentialAction::Hold {
                reason: "daily_loss_halted"
            }
        );
        assert_eq!(breached.risk_scale(), 0.0);
        drop(breached);
        let err = open_guard(day).unwrap_err();
        assert!(
            err.to_string()
                .contains("daily loss limit already breached")
        );
    }

    #[test]
    fn two_engines_sharing_lighter_quota_at_39_of_40_admit_at_most_one_concurrent_entry() {
        let dir = std::env::temp_dir().join(format!("aleph-seq-39-40-{}", uuid::Uuid::new_v4()));
        let quota_dir = dir.join("shared_quota");
        std::fs::create_dir_all(&quota_dir).unwrap();

        let make_cfg = |idx: u32| -> EntropyLighterConfig {
            let sub = dir.join(format!("s_{idx}"));
            std::fs::create_dir_all(&sub).unwrap();
            let mut cfg = base_test_cfg(&sub);
            cfg.persist_ms = 0;
            cfg.first_leg = SequentialLeg::Lighter;
            cfg.dynamic_leg_switching = false;
            cfg.lighter_budget.shared_quota_dir = Some(quota_dir.clone());
            cfg
        };
        let cfg_a = make_cfg(1);
        let cfg_b = make_cfg(2);
        let guard =
            DailyLossGuard::open(None, 0.05, 5_000.0, crate::daily_loss::utc_day_now()).unwrap();
        let mut eng_a =
            SequentialBasisEngine::new(cfg_a, SequentialLegConstraints::default(), 1, 1).unwrap();
        let mut eng_b =
            SequentialBasisEngine::new(cfg_b, SequentialLegConstraints::default(), 1, 2).unwrap();

        // Fill Lighter shared CreateOrder quota to 39/40.
        for i in 0..39u64 {
            assert!(
                eng_a
                    .budget_mut()
                    .try_admit_and_record_lighter_tx(
                        1_000 + i,
                        OrderIntentClass::RiskIncreasingEntry,
                        LighterTxType::CreateOrder,
                        1,
                    )
                    .unwrap()
                    .is_allowed()
            );
        }

        let e_b = book(2_000, 2_000, "99.98", "10", "100.00", "10");
        let l_b = book(2_000, 2_000, "100.25", "10", "100.27", "10");
        let barrier = std::sync::Barrier::new(2);
        let (res_a, res_b) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                barrier.wait();
                eng_a.on_books_with_context(
                    SequentialBooksInput {
                        now_ms: 2_000,
                        mono_ns: 2_000_000,
                        entropy_book: &e_b,
                        lighter_book: &l_b,
                        daily_loss: &guard,
                        reference_oracle_px: None,
                    },
                    BasisMarketContext::default(),
                )
            });
            let h2 = s.spawn(|| {
                barrier.wait();
                eng_b.on_books_with_context(
                    SequentialBooksInput {
                        now_ms: 2_000,
                        mono_ns: 2_000_000,
                        entropy_book: &e_b,
                        lighter_book: &l_b,
                        daily_loss: &guard,
                        reference_oracle_px: None,
                    },
                    BasisMarketContext::default(),
                )
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });

        let (mut allowed_count, mut blocked_count) = (0usize, 0usize);
        for a in [&res_a, &res_b] {
            match a {
                SequentialAction::DispatchLeg1 { .. } => allowed_count += 1,
                SequentialAction::Hold { reason } if *reason == "rate_budget_blocked" => {
                    blocked_count += 1;
                }
                _ => {}
            }
        }
        assert_eq!(allowed_count, 1, "at 39/40 strictly 1 instance may pass");
        assert_eq!(blocked_count, 1, "second instance MUST see 40/40 and block");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
