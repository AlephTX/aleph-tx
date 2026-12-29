//! Dedicated `Arcus <-> Hyperliquid HIP-3 (xyz)` cross-venue basis arbitrage engine (`Step 3`).
//!
//! Translates the OOS-candidate `EXP-ARB-A2` configuration into a standalone state machine
//! with durable intent journaling (`BasisJournal`), flight locks, residual-first hedging,
//! causal persistence, Leung-Li upper dislocation bounds, asymmetric adding-only inventory
//! laddering, and progressive intraday drawdown scaling (`DailyLossGuard::risk_scale`).

use crate::daily_loss::DailyLossGuard;
use crate::exchanges::arcus::{
    CancelLeasePolicy, ExecutionError as ArcusExecutionError, Fill as ArcusFill,
    Market as ArcusMarket, Order as ArcusOrder, OrderReceipt as ArcusOrderReceipt,
    Side as ArcusSide,
};
use crate::exchanges::hyperliquid::{
    AccountState as HlAccountState, ExecutionStatus as HlExecutionStatus, OpenOrder as HlOpenOrder,
    OrderLookup as HlOrderLookup, PerpAsset as HlPerpAsset, PerpMarket as HlPerpMarket,
    SubmissionError as HlSubmissionError, ValidatedBook,
};
use crate::execution::dms::{
    ARCUS_MAX_DAILY_DMS_FIRES_HARD, CancelLeasePreset, DEFAULT_MAX_DAILY_DMS_FIRES,
};
use crate::execution::journal::{
    ExecutionJournal, ExecutionJournalRecord, JournalRestartSummary, ReconciledRecovery,
    TornJournalTail, TurnoverPositionAudit, TurnoverSessionContext,
};
use crate::execution::types::{ArcusClientOrderId, JournalNs};
use crate::live_hedge::{
    IocIdentity, LOOKUP_SKEW_MS, LookupOutcome, account_confirmed_fill, classify_lookup,
};
use crate::order_budget::OrderBudgetConfig;
use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints, BasisMarketContext,
    BasisToxicityGuardConfig, FundingSettlementConfig, LatencyBudgetConfig, NormalizedLegBook,
    ResidualRecoveryPolicy, quantize_shared_step_qty, quantize_step_qty, session_regime_at,
};
use crate::strategy::kalman_basis::{KalmanBasisConfig, KalmanBasisSnapshot, SessionRegime};
use crate::strategy::oneleg::{BasisVenue, LegOrderPlan};
use crate::strategy::tail_risk::{
    AdlDeltaAction, AdlDeltaBreakerConfig, AdlRiskLevel, StablecoinPegSample, TailRiskAction,
    TailRiskAssessment, TailRiskConfig, VenueMarginSnapshot, evaluate_tail_risk,
};
use crate::strategy::venue_guards::{
    VenueMarketMetadata, VenuePreflightPolicy, evaluate_reference_oracle_divergence_bps,
    validate_venue_market_preflight,
};
use crate::venues::{
    CrossStablecoinHedgePolicy, CrossStablecoinTopologyEvaluation,
    MIN_CROSS_STABLECOIN_PEG_SOURCES, VenueExecutionCapability,
    select_execution_topology_with_policy,
};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

mod fills;
mod sequential;
pub(crate) use sequential::plan_sequential_leg2_at_touch;

fn default_entry_bp() -> f64 {
    10.0
}
fn default_max_entry_bp() -> f64 {
    35.0
}
fn default_persist_ms() -> u64 {
    100
}
fn default_true() -> bool {
    true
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
fn default_max_arcus_age_ms() -> u64 {
    250
}
pub const HL_MIN_ORDER_NOTIONAL_USD: f64 = 10.0;

fn default_max_hl_age_ms() -> u64 {
    5_000
}
fn default_max_venue_clock_skew_ms() -> u64 {
    2_000
}
fn default_slippage_bps() -> f64 {
    8.0
}
fn default_poll_interval_ms() -> u64 {
    250
}
fn default_account_refresh_interval_ms() -> u64 {
    1_000
}
fn default_max_hl_deployer_fee_scale() -> f64 {
    1.0
}
fn default_max_oracle_divergence_bps() -> f64 {
    25.0
}
fn default_max_oracle_age_ms() -> u64 {
    // One account-refresh interval of staleness tolerance by default. The oracle price is
    // refreshed with the account snapshot (account_refresh_interval_ms), so anything older
    // than roughly one refresh cycle is treated as stale for new-entry gating.
    2_000
}
fn default_bbo_shm_path() -> String {
    "/dev/shm/aleph-matrix".to_owned()
}
fn default_depth_shm_path() -> String {
    "/dev/shm/aleph-depth".to_owned()
}
fn default_arcus_shm_exchange_id() -> u8 {
    7
}
fn default_hl_shm_exchange_id() -> u8 {
    10
}
fn default_arcus_entry_fee_bps() -> f64 {
    2.25
}
fn default_arcus_exit_fee_bps() -> f64 {
    2.25
}
fn default_hl_entry_fee_bps() -> f64 {
    0.9
}
fn default_hl_exit_fee_bps() -> f64 {
    0.9
}
fn default_take_fraction() -> f64 {
    1.0
}
fn default_residual_policy() -> ResidualRecoveryPolicy {
    ResidualRecoveryPolicy::PreferHedgeVenue
}
fn default_equity_weight() -> f64 {
    1.0
}
fn default_leverage() -> f64 {
    1.0
}
fn default_max_mtm_drawdown_pct() -> f64 {
    0.0
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShmBookFeedConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_bbo_shm_path")]
    pub bbo_shm_path: String,
    #[serde(default = "default_depth_shm_path")]
    pub depth_shm_path: String,
    #[serde(default)]
    pub symbol_id: usize,
    #[serde(default = "default_arcus_shm_exchange_id")]
    pub arcus_exchange_id: u8,
    #[serde(default = "default_hl_shm_exchange_id")]
    pub hl_exchange_id: u8,
}

impl Default for ShmBookFeedConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bbo_shm_path: default_bbo_shm_path(),
            depth_shm_path: default_depth_shm_path(),
            symbol_id: 0,
            arcus_exchange_id: default_arcus_shm_exchange_id(),
            hl_exchange_id: default_hl_shm_exchange_id(),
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
            usize::from(self.arcus_exchange_id) < NUM_EXCHANGES
                && usize::from(self.hl_exchange_id) < NUM_EXCHANGES
                && self.arcus_exchange_id != self.hl_exchange_id,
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

fn default_corp_action_poll_interval_ms() -> u64 {
    300_000
}

fn default_corp_action_close_hour_utc() -> u32 {
    20
}

fn default_corp_action_close_minute_utc() -> u32 {
    55
}

/// Configuration for Arcus `GET /v1/corporateActions` monitoring and optional manual split schedule.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CorporateActionMonitorConfig {
    pub enabled: bool,
    pub poll_interval_ms: u64,
    pub close_hour_utc: u32,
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
            chrono::NaiveDate::parse_from_str(ex_date.trim(), "%Y-%m-%d").with_context(|| {
                format!("corporate_actions.scheduled_ex_date {ex_date:?} must be YYYY-MM-DD")
            })?;
        }
        Ok(())
    }

    /// Build a static [`CorporateActionGuard`] when `scheduled_ex_date` is configured.
    pub fn build_static_guard(
        &self,
        symbol: &str,
    ) -> Option<crate::strategy::slow_band::CorporateActionGuard> {
        let raw_date = self.scheduled_ex_date.as_deref()?.trim();
        let ex_date = chrono::NaiveDate::parse_from_str(raw_date, "%Y-%m-%d").ok()?;
        let announced_at_ms = self.scheduled_announced_at_ms.unwrap_or(0);
        crate::strategy::slow_band::CorporateActionGuard::split_for_ex_date(
            symbol,
            announced_at_ms,
            ex_date,
            self.close_hour_utc,
            self.close_minute_utc,
        )
    }
}

fn default_dms_max_daily_fires() -> u32 {
    DEFAULT_MAX_DAILY_DMS_FIRES
}

/// Pair dispatch topology for `arcus_xyz_basis`.
///
/// `Concurrent` preserves simultaneous Arcus + Hyperliquid IOC submission (default for
/// backward compatibility). `SequentialBounded` dispatches the static thin/lagging leg first,
/// verifies its confirmed fill quantity, and dispatches a P&L-bounded hedge on the second leg
/// (or flattens leg 1 if the move exceeds `oneleg_recovery` bounds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BasisExecutionMode {
    #[default]
    Concurrent,
    SequentialBounded,
}

/// Serializable DMS (`CancelLeaseSupervisor`) preset selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BasisDmsPreset {
    #[default]
    HighSafety,
    BudgetSaver,
}

impl BasisDmsPreset {
    pub const fn to_supervisor_preset(self) -> CancelLeasePreset {
        match self {
            Self::HighSafety => CancelLeasePreset::HighSafety,
            Self::BudgetSaver => CancelLeasePreset::BudgetSaver,
        }
    }

    pub const fn policy(self) -> CancelLeasePolicy {
        self.to_supervisor_preset().policy()
    }
}

/// Optional cross-process [`crate::order_budget::SharedQuotaBacking`] ledger paths for
/// `MultiBucketOrderBudget` pools.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BasisSharedQuotaConfig {
    pub arcus_ledger_path: Option<PathBuf>,
    pub hl_ledger_path: Option<PathBuf>,
    pub capacity: Option<u32>,
}

impl BasisSharedQuotaConfig {
    pub fn validate(&self) -> Result<()> {
        if let Some(cap) = self.capacity {
            ensure!(cap > 0, "shared_quota.capacity must be > 0");
        }
        if let Some(ref p) = self.arcus_ledger_path {
            ensure!(
                !p.as_os_str().is_empty(),
                "shared_quota.arcus_ledger_path must be non-empty when set"
            );
        }
        if let Some(ref p) = self.hl_ledger_path {
            ensure!(
                !p.as_os_str().is_empty(),
                "shared_quota.hl_ledger_path must be non-empty when set"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArcusXyzBasisConfig {
    pub network: String,
    pub arcus_symbol: String,
    pub hl_dex: String,
    pub hl_coin: String,
    #[serde(default = "default_entry_bp")]
    pub entry_bp: f64,
    #[serde(default)]
    pub exit_bp: f64,
    #[serde(default = "default_max_entry_bp")]
    pub max_entry_bp: f64,
    #[serde(default = "default_persist_ms")]
    pub persist_ms: u64,
    #[serde(default = "default_true")]
    pub post_trade_refresh_lock: bool,
    pub clip_usd: f64,
    pub max_notional_usd: f64,
    #[serde(default = "default_ladder_floor_frac")]
    pub ladder_floor_frac: f64,
    #[serde(default = "default_ladder_scale_bps")]
    pub ladder_scale_bps: f64,
    #[serde(default = "default_ladder_convex_power")]
    pub ladder_convex_power: f64,
    #[serde(default = "default_max_hold_ms")]
    pub max_hold_ms: u64,
    #[serde(default = "default_max_arcus_age_ms")]
    pub max_arcus_book_age_ms: u64,
    #[serde(default = "default_max_hl_age_ms")]
    pub max_hl_book_age_ms: u64,
    #[serde(default = "default_max_venue_clock_skew_ms")]
    pub max_venue_clock_skew_ms: u64,
    #[serde(default = "default_slippage_bps")]
    pub slippage_bps: f64,
    pub allocated_capital_usd: f64,
    pub daily_loss_limit_pct: f64,
    pub canary_max_order_usd: f64,
    pub canary_max_total_notional_usd: f64,
    #[serde(default = "default_true")]
    pub require_arcus_cancel_lease: bool,
    #[serde(default)]
    pub require_hl_growth_mode: Option<bool>,
    #[serde(default = "default_max_hl_deployer_fee_scale")]
    pub max_hl_deployer_fee_scale: f64,
    #[serde(default = "default_max_oracle_divergence_bps")]
    pub max_oracle_divergence_bps: f64,
    /// Maximum tolerated age (local receipt time minus oracle source time) of the HL oracle
    /// price before the divergence gate treats it as stale and blocks NEW entries (fail-closed).
    /// Reduce/close paths stay open. Guards against a stale cached oracle that still looks
    /// aligned to a freshly-moved book.
    #[serde(default = "default_max_oracle_age_ms")]
    pub max_oracle_age_ms: u64,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_account_refresh_interval_ms")]
    pub account_refresh_interval_ms: u64,
    #[serde(default)]
    pub order_budget: OrderBudgetConfig,
    #[serde(default)]
    pub tail_risk: TailRiskConfig,
    #[serde(default)]
    pub live_peg_sources_enabled: bool,
    #[serde(default)]
    pub adl_delta_breaker: AdlDeltaBreakerConfig,
    #[serde(default)]
    pub kalman_basis: Option<KalmanBasisConfig>,
    #[serde(default)]
    pub shm_book_feed: ShmBookFeedConfig,
    /// Explicit Arcus entry taker fee in bps (zero rebate; default 2.25 bp for RWA level_0).
    #[serde(default = "default_arcus_entry_fee_bps")]
    pub arcus_entry_fee_bps: f64,
    /// Explicit Arcus exit taker fee in bps (zero rebate; default 2.25 bp for RWA level_0).
    #[serde(default = "default_arcus_exit_fee_bps")]
    pub arcus_exit_fee_bps: f64,
    /// Explicit Hyperliquid entry taker fee in bps (default 0.90 bp for HIP-3 growth mode).
    #[serde(default = "default_hl_entry_fee_bps")]
    pub hl_entry_fee_bps: f64,
    /// Explicit Hyperliquid exit taker fee in bps (default 0.90 bp for HIP-3 growth mode).
    #[serde(default = "default_hl_exit_fee_bps")]
    pub hl_exit_fee_bps: f64,
    /// Fee rebate credit in bps (must remain 0.0 under zero-rebate accounting).
    #[serde(default)]
    pub fee_rebate_bps: f64,
    /// Fraction of fee-filtered profitable L2 depth to consume per entry (`(0.0, 1.0]`, default `1.0`).
    #[serde(default = "default_take_fraction")]
    pub take_fraction: f64,
    /// Residual / ADL recovery policy for the unified basis engine (`PreferHedgeVenue` by default).
    #[serde(default = "default_residual_policy")]
    pub residual_policy: ResidualRecoveryPolicy,
    /// Optional entry hurdle surcharge proportional to simultaneous top-of-book spread sum (`>= 0.0`).
    #[serde(default)]
    pub spread_cost_entry_coeff: f64,
    #[serde(default)]
    pub funding_settlement: FundingSettlementConfig,
    #[serde(default)]
    pub latency_budget: LatencyBudgetConfig,
    /// Enable WP3 slow-band mean-reversion entry gating (`false` preserves legacy test fixtures).
    #[serde(default)]
    pub slow_band_enabled: bool,
    /// WP3 slow-band rolling median, OU, and Leung-Li parameters.
    #[serde(default)]
    pub slow_band: crate::strategy::slow_band::SlowBandConfig,
    /// Enable WP3 3-gate staleness & asymmetric pause checks (`false` preserves legacy test fixtures).
    #[serde(default)]
    pub scan_gates_enabled: bool,
    /// WP3 scan staleness & asymmetric pause parameters.
    #[serde(default)]
    pub scan_gates: crate::strategy::scan_gates::ScanGateConfig,
    /// WP3 P&L-bounded single-leg recovery & hedge-leg fee ordering config.
    #[serde(default)]
    pub oneleg_recovery: crate::strategy::oneleg::OneLegRecoveryConfig,
    /// Optional minimum preserved net margin (bps) enforced via binary search on normal exits (`0.0` disables).
    #[serde(default)]
    pub min_protective_close_margin_bps: f64,
    /// Maximum MTM equity drawdown fraction before tripping sticky halt (`default 0.03`).
    #[serde(default = "default_max_mtm_drawdown_pct")]
    pub max_mtm_equity_drawdown_pct: f64,
    /// Optional read-only (`chmod 0444`) hard-cap file path enforced by live/canary runtime.
    #[serde(default)]
    pub hard_cap_file_path: Option<PathBuf>,
    /// Optional sticky manual-unlock halt state path enforced by RTS 6 runtime.
    #[serde(default)]
    pub halt_state_path: Option<PathBuf>,
    /// Dynamic equity allocation weight (`0.0` enforces exit-only mode).
    #[serde(default = "default_equity_weight")]
    pub equity_weight: f64,
    /// Reserved equity buffer on Arcus (USD) deducted before scaling dynamic max notional.
    #[serde(default)]
    pub equity_buffer_arcus_usd: f64,
    /// Reserved equity buffer on Hyperliquid (USD) deducted before scaling dynamic max notional.
    #[serde(default)]
    pub equity_buffer_hl_usd: f64,
    /// Dynamic leverage multiplier for `MaxNotional = weight * min(Eq_A - Buf_A, Eq_B - Buf_B) * leverage`.
    #[serde(default = "default_leverage")]
    pub leverage: f64,
    /// Arcus `GET /v1/corporateActions` polling and split/ex-date pre-cutoff guard config.
    #[serde(default)]
    pub corporate_actions: CorporateActionMonitorConfig,
    /// Opt-in execution topology (`Concurrent` default, `SequentialBounded` thin-leg-first).
    #[serde(default)]
    pub execution_mode: BasisExecutionMode,
    /// Optional cross-process `SharedQuotaBacking` paths for `MultiBucketOrderBudget`.
    #[serde(default)]
    pub shared_quota: BasisSharedQuotaConfig,
    /// Wave 2 `CancelLeaseSupervisor` policy preset (`HighSafety` = 30/10/8 default).
    #[serde(default)]
    pub dms_preset: BasisDmsPreset,
    /// Maximum DMS automatic triggers per UTC day before locking out new entries (`1..=10`).
    #[serde(default = "default_dms_max_daily_fires")]
    pub dms_max_daily_fires: u32,
    pub journal_path: PathBuf,
    pub daily_loss_state_path: PathBuf,
}

impl ArcusXyzBasisConfig {
    /// Convert this venue-specific profile into the unified [`BasisCoreConfig`].
    pub fn to_basis_core_config(&self) -> BasisCoreConfig {
        BasisCoreConfig {
            primary_venue_id: "arcus".into(),
            hedge_venue_id: if self.hl_dex.trim().is_empty() {
                "hyperliquid".into()
            } else {
                format!("hyperliquid:{}", self.hl_dex)
            },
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
            max_primary_book_age_ms: self.max_arcus_book_age_ms,
            max_hedge_book_age_ms: self.max_hl_book_age_ms,
            max_venue_clock_skew_ms: self.max_venue_clock_skew_ms,
            slippage_bps: self.slippage_bps,
            max_oracle_divergence_bps: self.max_oracle_divergence_bps,
            require_reference_oracle_for_entry: false,
            residual_policy: self.residual_policy,
            adl_delta_breaker: self.adl_delta_breaker,
            kalman_basis: self.kalman_basis,
            funding_settlement: self.funding_settlement,
            multi_oracle: None,
            latency_budget: self.latency_budget,
            spread_cost_entry_coeff: self.spread_cost_entry_coeff,
            primary_entry_fee_bps: self.arcus_entry_fee_bps,
            primary_exit_fee_bps: self.arcus_exit_fee_bps,
            hedge_entry_fee_bps: self.hl_entry_fee_bps,
            hedge_exit_fee_bps: self.hl_exit_fee_bps,
            fee_rebate_bps: self.fee_rebate_bps,
            take_fraction: self.take_fraction,
            session_bands: None,
            toxicity_guard: BasisToxicityGuardConfig::default(),
        }
    }

    /// Total 4-leg round-trip taker fee hurdle in bps with zero rebate credit.
    pub fn total_roundtrip_fee_bps(&self) -> f64 {
        self.arcus_entry_fee_bps
            + self.arcus_exit_fee_bps
            + self.hl_entry_fee_bps
            + self.hl_exit_fee_bps
    }

    /// Fractional Arcus fee rate for fill valuation (`bps / 10_000`).
    pub fn arcus_fee_rate(&self, is_exit: bool) -> f64 {
        let bps = if is_exit {
            self.arcus_exit_fee_bps
        } else {
            self.arcus_entry_fee_bps
        };
        bps / 10_000.0
    }

    /// Fractional Hyperliquid fee rate for fill valuation (`bps / 10_000`).
    pub fn hl_fee_rate(&self, is_exit: bool) -> f64 {
        let bps = if is_exit {
            self.hl_exit_fee_bps
        } else {
            self.hl_entry_fee_bps
        };
        bps / 10_000.0
    }

    /// Require Hyperliquid HIP-3 Growth Mode (`growth_mode == "enabled"`) by default on HIP-3 DEXes (`!hl_dex.is_empty()`).
    pub fn effective_require_hl_growth_mode(&self) -> bool {
        self.require_hl_growth_mode
            .unwrap_or_else(|| !self.hl_dex.trim().is_empty())
    }
    pub fn book_problem(
        &self,
        now_ms: u64,
        arc: &ArcusBookSnapshot,
        xyz: &ValidatedBook,
        xyz_rx_ms: u64,
    ) -> Option<&'static str> {
        let (p, h) = to_normalized_pair(arc, xyz, xyz_rx_ms);
        self.to_basis_core_config()
            .book_problem(now_ms, &p, &h)
            .map(translate_core_reason)
    }

    /// Largest additional quantity permitted at this leg's protected execution value.
    pub fn leg_capacity(
        &self,
        price: Decimal,
        position: Decimal,
        buy: bool,
        reduce_only: bool,
    ) -> Decimal {
        self.to_basis_core_config()
            .leg_capacity(price, position, buy, reduce_only)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            matches!(self.network.as_str(), "mainnet" | "testnet"),
            "network must be mainnet or testnet"
        );
        ensure!(
            !self.arcus_symbol.trim().is_empty() && !self.hl_coin.trim().is_empty(),
            "arcus_symbol and hl_coin must be non-empty"
        );
        if !self.hl_dex.is_empty() {
            let expected_prefix = format!("{}:", self.hl_dex);
            ensure!(
                self.hl_coin.starts_with(&expected_prefix)
                    && self.hl_coin.len() > expected_prefix.len(),
                "hl_coin '{}' must match hl_dex '{}' prefix",
                self.hl_coin,
                self.hl_dex
            );
        }
        ensure!(
            self.entry_bp.is_finite()
                && self.exit_bp.is_finite()
                && self.max_entry_bp.is_finite()
                && self.entry_bp > 0.0
                && self.max_entry_bp > self.entry_bp,
            "require finite 0 < entry_bp < max_entry_bp"
        );
        ensure!(
            self.clip_usd.is_finite()
                && self.max_notional_usd.is_finite()
                && self.clip_usd >= HL_MIN_ORDER_NOTIONAL_USD
                && self.max_notional_usd >= self.clip_usd,
            "require {HL_MIN_ORDER_NOTIONAL_USD:.1} <= clip_usd <= max_notional_usd"
        );
        ensure!(
            self.ladder_floor_frac.is_finite()
                && (0.0..1.0).contains(&self.ladder_floor_frac)
                && self.ladder_scale_bps.is_finite()
                && self.ladder_scale_bps >= 0.0
                && self.ladder_convex_power.is_finite()
                && self.ladder_convex_power >= 1.0,
            "invalid asymmetric ladder parameters"
        );
        ensure!(
            self.max_hold_ms >= 60_000
                && self.max_arcus_book_age_ms > 0
                && self.max_hl_book_age_ms > 0
                && self.max_venue_clock_skew_ms <= 30_000
                && self.poll_interval_ms >= if self.shm_book_feed.enabled { 10 } else { 50 }
                && self.account_refresh_interval_ms >= self.poll_interval_ms
                && self.account_refresh_interval_ms <= self.max_hl_book_age_ms,
            "invalid hold, freshness, clock-skew, or polling timing bounds"
        );
        ensure!(
            self.slippage_bps.is_finite() && self.slippage_bps > 0.0 && self.slippage_bps <= 100.0,
            "slippage_bps must be in (0, 100]"
        );
        ensure!(
            self.allocated_capital_usd.is_finite()
                && self.allocated_capital_usd > 0.0
                && self.daily_loss_limit_pct.is_finite()
                && self.daily_loss_limit_pct > 0.0
                && self.daily_loss_limit_pct < 1.0,
            "invalid allocated capital or daily loss limit"
        );
        ensure!(
            self.canary_max_order_usd.is_finite()
                && self.canary_max_total_notional_usd.is_finite()
                && self.canary_max_order_usd >= HL_MIN_ORDER_NOTIONAL_USD
                && self.canary_max_total_notional_usd >= self.canary_max_order_usd,
            "invalid canary order/notional caps"
        );
        ensure!(
            !self.journal_path.as_os_str().is_empty()
                && !self.daily_loss_state_path.as_os_str().is_empty(),
            "journal_path and daily_loss_state_path must be non-empty"
        );
        ensure!(
            self.max_hl_deployer_fee_scale.is_finite() && self.max_hl_deployer_fee_scale >= 0.0,
            "max_hl_deployer_fee_scale must be finite and >= 0"
        );
        ensure!(
            self.max_oracle_divergence_bps.is_finite() && self.max_oracle_divergence_bps > 0.0,
            "max_oracle_divergence_bps must be finite and > 0"
        );
        ensure!(
            self.max_oracle_age_ms >= self.poll_interval_ms,
            "max_oracle_age_ms ({}) must be >= poll_interval_ms ({})",
            self.max_oracle_age_ms,
            self.poll_interval_ms
        );
        self.order_budget.validate()?;
        if self.live_peg_sources_enabled {
            arcus_xyz_cross_stablecoin_policy(self.tail_risk.clone()).validate()?;
        } else {
            self.tail_risk.validate()?;
        }
        self.adl_delta_breaker.validate()?;
        // The ADL breaker's response/halt SLAs are measured against the loop that observes
        // the residual, which runs at most once per `poll_interval_ms`. If `halt_sla_ms` is
        // shorter than one poll, any residual that a single hedge attempt fails to clear is
        // re-observed only after `elapsed >= poll_interval_ms > halt_sla_ms`, so the breaker
        // escalates straight to HaltAndFlatten and the `EmergencyReduceLeg` response tier is
        // unreachable. Require the halt ceiling to span at least one observation cycle so the
        // configured SLAs reflect the architecture's actual detection cadence. (Account-sourced
        // ADL detection can lag a further `account_refresh_interval_ms`; the sub-100ms response
        // SLA is only physically reachable with a faster private-event inner loop, which is not
        // wired here — see docs/ARCUS_XYZ_BASIS_RUNBOOK.md.)
        ensure!(
            self.adl_delta_breaker.halt_sla_ms >= self.poll_interval_ms,
            "adl_delta_breaker.halt_sla_ms ({}) must be >= poll_interval_ms ({}): a sub-poll halt \
             SLA skips the reduce-only response tier and escalates directly to halt",
            self.adl_delta_breaker.halt_sla_ms,
            self.poll_interval_ms
        );
        if let Some(kalman) = &self.kalman_basis {
            kalman.validate()?;
        }
        self.shm_book_feed.validate()?;
        self.corporate_actions.validate()?;
        ensure!(
            self.arcus_entry_fee_bps.is_finite()
                && self.arcus_exit_fee_bps.is_finite()
                && self.hl_entry_fee_bps.is_finite()
                && self.hl_exit_fee_bps.is_finite()
                && self.arcus_entry_fee_bps >= 0.0
                && self.arcus_exit_fee_bps >= 0.0
                && self.hl_entry_fee_bps >= 0.0
                && self.hl_exit_fee_bps >= 0.0,
            "explicit 4-leg fee rates must be finite and >= 0"
        );
        ensure!(
            self.fee_rebate_bps.is_finite() && self.fee_rebate_bps.abs() <= f64::EPSILON,
            "fee_rebate_bps must be 0.0 under zero-rebate accounting"
        );
        ensure!(
            self.take_fraction.is_finite() && self.take_fraction > 0.0 && self.take_fraction <= 1.0,
            "take_fraction must be finite and in (0.0, 1.0]"
        );
        self.shared_quota.validate()?;
        ensure!(
            (1..=ARCUS_MAX_DAILY_DMS_FIRES_HARD).contains(&self.dms_max_daily_fires),
            "dms_max_daily_fires must be in 1..={ARCUS_MAX_DAILY_DMS_FIRES_HARD}"
        );
        if let Some(bypass_bp) = self
            .oneleg_recovery
            .hl_leg1_passive_exit_ioc_bypass_edge_bps
        {
            ensure!(
                bypass_bp.is_finite() && (-50.0..=200.0).contains(&bypass_bp),
                "hl_leg1_passive_exit_ioc_bypass_edge_bps must be finite and in [-50, 200]"
            );
        }
        self.to_basis_core_config().validate()?;
        Ok(())
    }

    /// Live canary guard: requires explicit opt-out from `dry_run` and tight notional bounds.
    pub fn validate_canary_caps(&self) -> Result<()> {
        self.validate()?;
        ensure!(
            !self.dry_run,
            "refusing live canary while dry_run = true in config"
        );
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

/// Preflight gate for Hyperliquid HIP-3 / native perp markets, delegating to the
/// venue-agnostic [`validate_venue_market_preflight`] boundary.
pub fn validate_hl_market_preflight(
    market: &HlPerpMarket,
    cfg: &ArcusXyzBasisConfig,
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
        venue_id: "hyperliquid".into(),
        symbol: market.asset.name.clone(),
        is_delisted: market.asset.is_delisted,
        fee_discount_mode: market.asset.growth_mode.clone(),
        fee_scale,
        oracle_price: Some(market.oracle_price),
    };
    let policy = VenuePreflightPolicy {
        require_fee_discount_mode: cfg
            .effective_require_hl_growth_mode()
            .then(|| "enabled".to_owned()),
        max_fee_scale: cfg.max_hl_deployer_fee_scale,
    };
    validate_venue_market_preflight(&meta, &policy)
}

/// Evaluate cross-venue execution mid vs Hyperliquid oracle divergence via [`evaluate_reference_oracle_divergence_bps`].
pub fn evaluate_oracle_divergence_bps(
    arcus_ref_px: Decimal,
    hl_oracle_px: Decimal,
    max_divergence_bps: f64,
) -> Result<(f64, TailRiskAction)> {
    evaluate_reference_oracle_divergence_bps(arcus_ref_px, hl_oracle_px, max_divergence_bps)
}

/// Top-of-book Arcus snapshot keeping venue source time separate from local receipt time.
#[derive(Debug, Clone)]
pub struct ArcusBookSnapshot {
    pub source_ms: u64,
    pub receipt_ms: u64,
    pub bid_px: Decimal,
    pub bid_sz: Decimal,
    pub ask_px: Decimal,
    pub ask_sz: Decimal,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BasisAction {
    Hold {
        reason: &'static str,
    },
    HaltAndFlatten {
        net_delta_base: f64,
        elapsed_ms: u64,
        reason: String,
    },
    EmergencyReduceArcus {
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        reduce_only: bool,
    },
    HedgeResidualXyz {
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        reduce_only: bool,
    },
    ExitPairIoc {
        direction_arcus_buy: bool,
        qty: Decimal,
        arcus_limit_px: Decimal,
        xyz_limit_px: Decimal,
        timed_out: bool,
    },
    EnterPairIoc {
        direction_arcus_buy: bool,
        qty: Decimal,
        arcus_limit_px: Decimal,
        xyz_limit_px: Decimal,
        raw_edge_bp: f64,
        req_edge_bp: f64,
        brake_scale: f64,
    },
}

/// Quantize base size down conservatively to HL's lot precision (`sz_decimals`) via [`quantize_step_qty`].
pub fn quantize_hl_base_qty(raw_qty: Decimal, hl_sz_decimals: u32) -> Result<Decimal> {
    ensure!(
        raw_qty > Decimal::ZERO && hl_sz_decimals <= 6,
        "invalid HL quantization parameters"
    );
    let hl_step = Decimal::new(1, hl_sz_decimals).normalize();
    quantize_step_qty(raw_qty, hl_step)
}

/// Quantize base size down onto the exact common LCM grid of Arcus `step_size` and HL `sz_decimals`.
pub fn quantize_shared_base_qty(
    raw_qty: Decimal,
    arcus_step: Decimal,
    hl_sz_decimals: u32,
) -> Result<Decimal> {
    ensure!(
        raw_qty > Decimal::ZERO && arcus_step > Decimal::ZERO && hl_sz_decimals <= 6,
        "invalid quantization parameters"
    );
    let hl_step = Decimal::new(1, hl_sz_decimals).normalize();
    let q = quantize_shared_step_qty(raw_qty, arcus_step, hl_step)?;
    if q > Decimal::ZERO {
        ensure!(
            q.scale() <= hl_sz_decimals,
            "quantized qty {q} exceeds hl_sz_decimals {hl_sz_decimals}"
        );
    }
    Ok(q)
}

#[derive(Debug, Clone, Copy)]
pub struct VenueOrderConstraints {
    pub arcus_step_size: Decimal,
    pub arcus_min_order_size: Decimal,
    pub arcus_min_order_notional_usd: f64,
    pub hl_sz_decimals: u32,
    pub hl_min_order_notional_usd: f64,
}

impl Default for VenueOrderConstraints {
    fn default() -> Self {
        Self {
            arcus_step_size: Decimal::new(1, 6),
            arcus_min_order_size: Decimal::new(1, 6),
            arcus_min_order_notional_usd: 5.0,
            hl_sz_decimals: 2,
            hl_min_order_notional_usd: HL_MIN_ORDER_NOTIONAL_USD,
        }
    }
}

impl VenueOrderConstraints {
    pub fn to_basis_leg_constraints(&self) -> BasisLegConstraints {
        BasisLegConstraints {
            primary_step_size: self.arcus_step_size,
            primary_min_order_size: self.arcus_min_order_size,
            primary_min_order_notional_usd: self.arcus_min_order_notional_usd,
            hedge_step_size: Decimal::new(1, self.hl_sz_decimals).normalize(),
            hedge_min_order_size: Decimal::new(1, self.hl_sz_decimals).normalize(),
            hedge_min_order_notional_usd: self.hl_min_order_notional_usd,
            ..Default::default()
        }
    }

    pub fn from_markets(arc: &ArcusMarket, hl: &HlPerpAsset) -> Result<Self> {
        ArcusLegPnlTracker::require_usd_quote(&arc.quote_asset)?;
        ensure!(
            arc.step_size > Decimal::ZERO
                && arc.min_order_size >= Decimal::ZERO
                && arc.min_order_notional >= Decimal::ZERO
                && hl.sz_decimals <= 6,
            "invalid venue market constraints"
        );
        let arc_min_ntl = arc
            .min_order_notional
            .to_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .context("invalid Arcus min_order_notional")?;
        Ok(Self {
            arcus_step_size: arc.step_size,
            arcus_min_order_size: arc.min_order_size.max(arc.step_size),
            arcus_min_order_notional_usd: arc_min_ntl,
            hl_sz_decimals: hl.sz_decimals,
            hl_min_order_notional_usd: HL_MIN_ORDER_NOTIONAL_USD,
        })
    }

    pub fn min_entry_notional_usd(&self) -> f64 {
        HL_MIN_ORDER_NOTIONAL_USD
            .max(self.hl_min_order_notional_usd)
            .max(self.arcus_min_order_notional_usd)
    }
}

/// Average-cost Arcus leg PnL estimator from verified fills and local mid price.
/// Kept distinct from reported Hyperliquid equity in diagnostics/alerts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArcusLegPnlTracker {
    #[serde(with = "rust_decimal::serde::str")]
    position: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    avg_cost: Decimal,
    realized_pnl_usd: f64,
    // The wire name is shared with earlier binaries that accrued model fees.
    #[serde(rename = "estimated_fees_usd")]
    fees_usd: f64,
    resynced: bool,
}

impl ArcusLegPnlTracker {
    pub fn new(initial_pos: Decimal, initial_mid: Option<Decimal>) -> Self {
        let avg_cost = if initial_pos == Decimal::ZERO {
            Decimal::ZERO
        } else {
            initial_mid
                .filter(|m| *m > Decimal::ZERO)
                .unwrap_or(Decimal::ZERO)
        };
        Self {
            position: initial_pos,
            avg_cost,
            realized_pnl_usd: 0.0,
            fees_usd: 0.0,
            resynced: false,
        }
    }

    pub fn position(&self) -> Decimal {
        self.position
    }

    pub fn avg_cost(&self) -> Decimal {
        self.avg_cost
    }

    pub fn realized_pnl_usd(&self) -> f64 {
        self.realized_pnl_usd
    }

    pub fn estimated_fees_usd(&self) -> f64 {
        self.fees_usd
    }

    pub fn resynced(&self) -> bool {
        self.resynced
    }

    /// Anchor cost basis on first live mid observation when session resumed with existing inventory.
    pub fn anchor_initial_if_unpriced(&mut self, mark_mid: Decimal) {
        if self.position != Decimal::ZERO
            && self.avg_cost == Decimal::ZERO
            && mark_mid > Decimal::ZERO
        {
            self.avg_cost = mark_mid;
        }
    }

    pub(crate) fn require_usd_quote(quote_asset: &str) -> Result<()> {
        ensure!(
            quote_asset.eq_ignore_ascii_case("USD"),
            "Arcus XYZ equity requires USD quote currency"
        );
        Ok(())
    }

    pub(crate) fn record_verified_fill(
        &mut self,
        side: ArcusSide,
        proof: &VerifiedLegTerminal,
        quote_asset: &str,
    ) -> Result<()> {
        Self::require_usd_quote(quote_asset)?;
        let fee = proof
            .arcus_fee_quote
            .context("missing verified Arcus fee")?;
        if proof.filled_qty.is_zero() {
            ensure!(fee.is_zero(), "Arcus fee without a fill");
            return Ok(());
        }
        let price = proof
            .avg_price
            .filter(|p| *p > Decimal::ZERO)
            .context("missing verified Arcus fill price")?;
        let new_fees = self.fees_usd
            + fee
                .to_f64()
                .context("Arcus fee outside USD valuation range")?;
        ensure!(new_fees.is_finite(), "Arcus cumulative fee overflow");
        self.apply_fill_position(matches!(side, ArcusSide::Buy), proof.filled_qty, price);
        self.fees_usd = new_fees;
        Ok(())
    }

    pub fn record_fill(
        &mut self,
        is_buy: bool,
        filled_qty: Decimal,
        avg_price: Decimal,
        fee_rate: f64,
    ) {
        if filled_qty <= Decimal::ZERO || avg_price <= Decimal::ZERO {
            return;
        }
        if fee_rate.is_finite()
            && fee_rate > 0.0
            && let Some(notional) = (filled_qty * avg_price).to_f64()
        {
            self.fees_usd += notional * fee_rate;
        }
        self.apply_fill_position(is_buy, filled_qty, avg_price);
    }

    fn apply_fill_position(&mut self, is_buy: bool, filled_qty: Decimal, avg_price: Decimal) {
        let sign = if is_buy { Decimal::ONE } else { -Decimal::ONE };
        if self.position == Decimal::ZERO || self.position.is_sign_positive() == is_buy {
            let new_abs = self.position.abs() + filled_qty;
            if self.avg_cost > Decimal::ZERO || self.position == Decimal::ZERO {
                self.avg_cost =
                    (self.position.abs() * self.avg_cost + filled_qty * avg_price) / new_abs;
            }
            self.position += sign * filled_qty;
            return;
        }
        let close_qty = filled_qty.min(self.position.abs());
        if self.avg_cost > Decimal::ZERO {
            let close_sign = if self.position > Decimal::ZERO {
                Decimal::ONE
            } else {
                -Decimal::ONE
            };
            let realized = close_qty * (avg_price - self.avg_cost) * close_sign;
            if let Some(r_f64) = realized.to_f64() {
                self.realized_pnl_usd += r_f64;
            }
        }
        self.position += sign * close_qty;
        let remainder = filled_qty - close_qty;
        if self.position == Decimal::ZERO {
            self.avg_cost = Decimal::ZERO;
        }
        if remainder > Decimal::ZERO {
            self.position = sign * remainder;
            self.avg_cost = avg_price;
        }
    }

    pub fn sync_position(&mut self, venue_pos: Decimal, mark_mid: Option<Decimal>) {
        if venue_pos == self.position {
            return;
        }
        self.resynced = true;
        if venue_pos == Decimal::ZERO {
            self.position = Decimal::ZERO;
            self.avg_cost = Decimal::ZERO;
            return;
        }
        let mark = mark_mid.filter(|m| *m > Decimal::ZERO);
        if self.position == Decimal::ZERO
            || self.position.is_sign_positive() != venue_pos.is_sign_positive()
        {
            self.position = venue_pos;
            self.avg_cost = mark.unwrap_or(Decimal::ZERO);
        } else if venue_pos.abs() > self.position.abs() {
            let extra = venue_pos.abs() - self.position.abs();
            if self.avg_cost > Decimal::ZERO
                && let Some(m) = mark
            {
                self.avg_cost = (self.position.abs() * self.avg_cost + extra * m) / venue_pos.abs();
            }
            self.position = venue_pos;
        } else {
            self.position = venue_pos;
        }
    }

    pub fn estimated_total_pnl_usd(&self, current_mid: f64) -> Option<f64> {
        let base = self.realized_pnl_usd - self.fees_usd;
        if self.position == Decimal::ZERO {
            return Some(base);
        }
        if !current_mid.is_finite() || current_mid <= 0.0 || self.avg_cost <= Decimal::ZERO {
            return None;
        }
        let pos = self.position.to_f64()?;
        let cost = self.avg_cost.to_f64()?;
        Some(base + pos * (current_mid - cost))
    }
}

/// Combine reported Hyperliquid equity delta with estimated Arcus fill/mid PnL for loss guarding.
pub fn combined_guard_equity_usd(
    allocated_capital_usd: f64,
    hl_equity_delta_usd: f64,
    arcus_estimated_pnl_usd: Option<f64>,
) -> f64 {
    let hl = if hl_equity_delta_usd.is_finite() {
        hl_equity_delta_usd
    } else {
        0.0
    };
    let arc = arcus_estimated_pnl_usd
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    allocated_capital_usd + hl + arc
}

/// Conservatively align an IOC price bound inside the active Arcus tick grid.
pub fn quantize_arcus_limit_price(
    raw_price: Decimal,
    market: &ArcusMarket,
    is_buy: bool,
) -> Result<Decimal> {
    crate::exchanges::arcus::quantize_price_for_ticks(
        raw_price,
        market.tick_size,
        &market.tick_tiers,
        is_buy,
    )
}

pub(crate) fn to_normalized_pair(
    arc: &ArcusBookSnapshot,
    xyz: &ValidatedBook,
    xyz_rx_ms: u64,
) -> (NormalizedLegBook, NormalizedLegBook) {
    let p = NormalizedLegBook {
        source_ms: arc.source_ms,
        receipt_ms: arc.receipt_ms,
        bid_px: arc.bid_px,
        bid_sz: arc.bid_sz,
        ask_px: arc.ask_px,
        ask_sz: arc.ask_sz,
        bids: vec![(arc.bid_px, arc.bid_sz)],
        asks: vec![(arc.ask_px, arc.ask_sz)],
    };
    let h = NormalizedLegBook {
        source_ms: xyz.bbo.timestamp_ms,
        receipt_ms: xyz_rx_ms,
        bid_px: xyz.bbo.bid,
        bid_sz: xyz.bbo.bid_size,
        ask_px: xyz.bbo.ask,
        ask_sz: xyz.bbo.ask_size,
        bids: xyz.bids.clone(),
        asks: xyz.asks.clone(),
    };
    (p, h)
}

fn translate_core_reason(reason: &'static str) -> &'static str {
    match reason {
        "invalid_primary_book" => "invalid_arcus_book",
        "invalid_hedge_book" => "invalid_xyz_book",
        "invalid_primary_receipt_time" => "invalid_arcus_receipt_time",
        "stale_primary_book" => "stale_arcus_book",
        "invalid_hedge_receipt_time" => "invalid_xyz_receipt_time",
        "stale_hedge_book" => "stale_xyz_book",
        "invalid_primary_source_time" => "invalid_arcus_source_time",
        "stale_primary_source_book" => "stale_arcus_source_book",
        "invalid_hedge_source_time" => "invalid_xyz_source_time",
        "stale_hedge_source_book" => "stale_xyz_source_book",
        "primary_px_overflow" => "arc_px_overflow",
        "hedge_px_overflow" => "xyz_px_overflow",
        "primary_lease_required" => "arcus_cancel_lease_required",
        other => other,
    }
}

#[derive(Debug, Default)]
pub struct BasisEngineCounters {
    pub entries_emitted: u64,
    pub exits_emitted: u64,
    pub residual_hedges_emitted: u64,
    pub residual_blocked: u64,
    pub leung_li_blocked: u64,
    pub persist_reset_count: u64,
    pub brake_scaled_count: u64,
}

#[derive(Debug)]
pub struct ArcusXyzBasisEngine {
    config: ArcusXyzBasisConfig,
    constraints: VenueOrderConstraints,
    core: BasisCoreEngine,
    slow_band: crate::strategy::slow_band::SlowBandTracker,
    scan_gates: crate::strategy::scan_gates::ScanGateEvaluator,
    lot_book: crate::strategy::lots::LotBook,
    corp_action: Option<crate::strategy::slow_band::CorporateActionGuard>,
    mtm_stop: Option<crate::strategy::slow_band::MtmEquityStopLoss>,
    dynamic_max_notional_override_usd: Option<f64>,
    pub counters: BasisEngineCounters,
}

impl ArcusXyzBasisEngine {
    pub fn new(config: ArcusXyzBasisConfig) -> Result<Self> {
        config.validate()?;
        ensure!(
            config.equity_weight.is_finite() && config.equity_weight >= 0.0,
            "equity_weight must be >= 0"
        );
        ensure!(
            config.leverage.is_finite() && config.leverage >= 0.0,
            "leverage must be >= 0"
        );
        ensure!(
            config.max_mtm_equity_drawdown_pct.is_finite()
                && config.max_mtm_equity_drawdown_pct >= 0.0,
            "max_mtm_equity_drawdown_pct must be >= 0"
        );
        let constraints = VenueOrderConstraints::default();
        let core = BasisCoreEngine::new(
            config.to_basis_core_config(),
            constraints.to_basis_leg_constraints(),
        )?;
        let slow_band = crate::strategy::slow_band::SlowBandTracker::new(config.slow_band.clone());
        let scan_gates =
            crate::strategy::scan_gates::ScanGateEvaluator::new(config.scan_gates.clone());
        Ok(Self {
            config,
            constraints,
            core,
            slow_band,
            scan_gates,
            lot_book: crate::strategy::lots::LotBook::default(),
            corp_action: None,
            mtm_stop: None,
            dynamic_max_notional_override_usd: None,
            counters: BasisEngineCounters::default(),
        })
    }

    pub fn set_dynamic_max_notional_usd(&mut self, cap_usd: Option<f64>) {
        self.dynamic_max_notional_override_usd =
            cap_usd.map(|v| if v.is_finite() { v.max(0.0) } else { 0.0 });
    }

    pub fn dynamic_max_notional_usd(&self) -> f64 {
        self.dynamic_max_notional_override_usd
            .unwrap_or(self.config.max_notional_usd)
    }

    pub fn config(&self) -> &ArcusXyzBasisConfig {
        &self.config
    }

    pub fn slow_band(&self) -> &crate::strategy::slow_band::SlowBandTracker {
        &self.slow_band
    }

    pub fn scan_gates(&self) -> &crate::strategy::scan_gates::ScanGateEvaluator {
        &self.scan_gates
    }

    pub fn lot_book(&self) -> &crate::strategy::lots::LotBook {
        &self.lot_book
    }

    pub fn lot_book_mut(&mut self) -> &mut crate::strategy::lots::LotBook {
        &mut self.lot_book
    }

    pub fn record_hedge_miss(&mut self, now_ms: i64) {
        self.scan_gates.record_hedge_miss(now_ms);
    }

    pub fn set_corporate_action(
        &mut self,
        guard: Option<crate::strategy::slow_band::CorporateActionGuard>,
    ) {
        self.corp_action = guard;
    }

    pub fn corporate_action(&self) -> Option<&crate::strategy::slow_band::CorporateActionGuard> {
        self.corp_action.as_ref()
    }

    pub fn update_mtm_equity(&mut self, total_mtm_equity_usd: f64) -> bool {
        if !(self.config.max_mtm_equity_drawdown_pct.is_finite()
            && self.config.max_mtm_equity_drawdown_pct > 0.0)
        {
            return false;
        }
        let stop = self.mtm_stop.get_or_insert_with(|| {
            crate::strategy::slow_band::MtmEquityStopLoss::new(
                total_mtm_equity_usd,
                self.config.max_mtm_equity_drawdown_pct,
                0.0,
            )
        });
        stop.update_total_equity(total_mtm_equity_usd)
    }

    /// Opted-in MTM stop state (anchor, peak, breach) for persistence across restarts.
    pub fn mtm_stop_state(&self) -> Option<&crate::strategy::slow_band::MtmEquityStopLoss> {
        self.mtm_stop.as_ref()
    }

    /// Restore a persisted MTM stop so drawdown keeps its original anchor and peak across
    /// restarts. The configured limit replaces the stored one. Ignored when the stop is disabled.
    pub fn restore_mtm_stop(&mut self, mut stop: crate::strategy::slow_band::MtmEquityStopLoss) {
        let pct = self.config.max_mtm_equity_drawdown_pct;
        if !(pct.is_finite() && pct > 0.0) {
            return;
        }
        stop.max_drawdown_pct = pct;
        self.mtm_stop = Some(stop);
    }

    pub fn select_leg_plan(
        &self,
        direction_arcus_buy: bool,
    ) -> crate::strategy::oneleg::LegOrderPlan {
        crate::strategy::oneleg::select_leg_plan_for_config(
            direction_arcus_buy,
            self.config
                .arcus_entry_fee_bps
                .max(self.config.arcus_exit_fee_bps),
            self.config
                .hl_entry_fee_bps
                .max(self.config.hl_exit_fee_bps),
            &self.config.oneleg_recovery,
        )
    }

    fn sync_counters(&mut self) {
        let c = &self.core.counters;
        self.counters = BasisEngineCounters {
            entries_emitted: c.entries_emitted,
            exits_emitted: c.exits_emitted,
            residual_hedges_emitted: c.hedge_residual_hedges + c.primary_residual_hedges,
            residual_blocked: c.residual_blocked,
            leung_li_blocked: c.leung_li_blocked,
            persist_reset_count: c.persist_reset_count,
            brake_scaled_count: c.brake_scaled_count,
        };
    }

    pub fn core(&self) -> &BasisCoreEngine {
        &self.core
    }

    pub fn set_constraints(&mut self, constraints: VenueOrderConstraints) {
        self.constraints = constraints;
        self.core
            .set_constraints(constraints.to_basis_leg_constraints());
    }

    pub fn constraints(&self) -> VenueOrderConstraints {
        self.constraints
    }

    pub fn residual_blocked(&self) -> Option<&'static str> {
        self.core.residual_blocked()
    }

    pub fn inv_arc(&self) -> Decimal {
        self.core.inv_primary()
    }

    pub fn inv_xyz(&self) -> Decimal {
        self.core.inv_hedge()
    }
    pub fn in_flight(&self) -> bool {
        self.core.in_flight()
    }
    pub fn clear_undispatched_in_flight(&mut self) {
        self.core.clear_undispatched_in_flight();
    }
    pub fn last_kalman_snapshot(&self) -> Option<KalmanBasisSnapshot> {
        self.core.last_kalman_snapshot()
    }
    pub fn unplanned_residual_since_ms(&self) -> Option<u64> {
        self.core.unplanned_residual_since_ms()
    }

    /// Evaluate unplanned paired-leg delta for sub-100ms ADL recovery / 200ms halt escalation.
    pub fn evaluate_adl_delta(&self, now_ms: u64) -> Result<AdlDeltaAction> {
        self.core.evaluate_adl_delta(now_ms)
    }

    /// Reconcile venue positions cleanly after a dispatch settles or on startup.
    pub fn reconcile_positions(
        &mut self,
        inv_arc: Decimal,
        inv_xyz: Decimal,
        arc_rx_ms: u64,
        xyz_rx_ms: u64,
        now_ms: u64,
    ) {
        self.core
            .reconcile_positions(inv_arc, inv_xyz, arc_rx_ms, xyz_rx_ms, now_ms);
    }

    /// Evaluate the latest cross-venue snapshots using dynamic UTC/ET [`session_regime_at`].
    pub fn on_books(
        &mut self,
        now_ms: u64,
        arc: &ArcusBookSnapshot,
        xyz: &ValidatedBook,
        xyz_rx_ms: u64,
        daily_loss: &DailyLossGuard,
        cancel_lease_ok: bool,
    ) -> BasisAction {
        self.on_books_with_regime(ArcusXyzBooksInput {
            now_ms,
            arc,
            xyz,
            xyz_rx_ms,
            daily_loss,
            cancel_lease_ok,
            reference_oracle_px: None,
            regime: session_regime_at(now_ms),
        })
    }

    /// Evaluate cross-venue snapshots under an explicit market session regime
    /// via the unified [`BasisCoreEngine`].
    pub fn on_books_with_regime(&mut self, inp: ArcusXyzBooksInput<'_>) -> BasisAction {
        self.on_books_with_context(inp, BasisMarketContext::default())
    }

    /// Full context evaluation delegating directly to [`BasisCoreEngine::on_books_with_context`].
    pub fn on_books_with_context(
        &mut self,
        inp: ArcusXyzBooksInput<'_>,
        ctx: BasisMarketContext<'_>,
    ) -> BasisAction {
        let ArcusXyzBooksInput {
            now_ms,
            arc,
            xyz,
            xyz_rx_ms,
            daily_loss,
            cancel_lease_ok,
            reference_oracle_px,
            regime,
        } = inp;
        let (p_book, h_book) = to_normalized_pair(arc, xyz, xyz_rx_ms);
        let p_mid = (p_book.bid_px + p_book.ask_px) / Decimal::TWO;
        let h_mid = (h_book.bid_px + h_book.ask_px) / Decimal::TWO;
        let h_mid_f64 = h_mid.to_f64().unwrap_or(0.0);
        let raw_mid_basis_bps = if p_mid > Decimal::ZERO && h_mid > Decimal::ZERO {
            ((h_mid - p_mid) / p_mid).to_f64().unwrap_or(0.0) * 10_000.0
        } else {
            0.0
        };
        self.scan_gates.on_hedge_tick(xyz_rx_ms as i64, h_mid_f64);
        self.slow_band
            .observe(now_ms as i64, raw_mid_basis_bps, regime);

        let sb_decision = self.slow_band.evaluate(
            now_ms as i64,
            raw_mid_basis_bps,
            regime,
            self.corp_action.as_ref(),
            self.mtm_stop.as_ref(),
        );
        if sb_decision.force_flat {
            let reason = if self.mtm_stop.as_ref().is_some_and(|m| m.breached) {
                "mtm_equity_stop_loss"
            } else {
                "corporate_action_force_flat"
            };
            if self.core.inv_primary().abs() > Decimal::ZERO
                || self.core.inv_hedge().abs() > Decimal::ZERO
            {
                return BasisAction::HaltAndFlatten {
                    net_delta_base: (self.core.inv_primary() + self.core.inv_hedge())
                        .to_f64()
                        .unwrap_or(0.0),
                    elapsed_ms: 0,
                    reason: reason.to_string(),
                };
            }
            return BasisAction::Hold { reason };
        }

        let mut wp3_open_block: Option<&'static str> = None;
        if self.config.equity_weight <= 0.0 {
            wp3_open_block = Some("equity_weight_zero_exit_only");
        }
        if self.config.scan_gates_enabled {
            let scan_status = self.scan_gates.evaluate(
                now_ms as i64,
                Some(p_book.source_ms as i64),
                p_book.receipt_ms as i64,
                Some(h_book.source_ms as i64),
                h_book.receipt_ms as i64,
            );
            if !scan_status.allows_exit {
                let reason = match scan_status.reason.as_deref() {
                    Some("scan_gate_hedge_quiet") => "scan_gate_hedge_quiet",
                    Some("scan_gate_age_plus_arrival_latency") => {
                        "scan_gate_age_plus_arrival_latency"
                    }
                    _ => "scan_gate_exit_stale",
                };
                return BasisAction::Hold { reason };
            }
            if !scan_status.allows_open && wp3_open_block.is_none() {
                wp3_open_block = Some(match scan_status.reason.as_deref() {
                    Some("scan_gate_io_momentum") => "scan_gate_io_momentum",
                    Some("hedge_misses_threshold") | Some("hedge_60s_move_exceeded") => {
                        "scan_gate_asymmetric_open_pause"
                    }
                    _ => "scan_gate_blocked",
                });
            }
        }
        if sb_decision
            .reason
            .starts_with("corporate_action_open_halted")
            && wp3_open_block.is_none()
        {
            wp3_open_block = Some("corporate_action_open_halted");
        }
        if self.config.slow_band_enabled && !sb_decision.allows_open && wp3_open_block.is_none() {
            wp3_open_block = Some(match sb_decision.reason.as_str() {
                "slow_band_warmup_exit_only" => "slow_band_warmup_exit_only",
                "ou_kappa_too_slow" => "ou_kappa_too_slow",
                "ou_not_stationary" => "ou_not_stationary",
                "ou_s_score_below_entry" => "ou_s_score_below_entry",
                "within_regime_bandwidth" => "within_regime_bandwidth",
                r if r.starts_with("corporate_action_open_halted") => {
                    "corporate_action_open_halted"
                }
                _ => "slow_band_blocked",
            });
        }

        let effective_lease_ok = cancel_lease_ok && wp3_open_block.is_none();
        let core_action = self.core.on_books_with_context(
            crate::strategy::basis_core::BasisCoreBooksInput {
                now_ms,
                primary: &p_book,
                hedge: &h_book,
                daily_loss,
                primary_lease_ok: effective_lease_ok,
                reference_oracle_px,
                regime,
            },
            ctx,
        );
        self.sync_counters();
        match core_action {
            BasisCoreAction::Hold { reason } => {
                if reason == "primary_lease_required" && cancel_lease_ok {
                    BasisAction::Hold {
                        reason: wp3_open_block.unwrap_or("wp3_gate_blocked"),
                    }
                } else {
                    BasisAction::Hold {
                        reason: translate_core_reason(reason),
                    }
                }
            }
            BasisCoreAction::HaltAndFlatten {
                net_delta_base,
                elapsed_ms,
                reason,
            } => BasisAction::HaltAndFlatten {
                net_delta_base,
                elapsed_ms,
                reason,
            },
            BasisCoreAction::EmergencyReducePrimary {
                is_buy,
                qty,
                limit_price,
                reduce_only,
            } => BasisAction::EmergencyReduceArcus {
                is_buy,
                qty,
                limit_price,
                reduce_only,
            },
            BasisCoreAction::EmergencyReduceHedge {
                is_buy,
                qty,
                limit_price,
                reduce_only,
            } => BasisAction::HedgeResidualXyz {
                is_buy,
                qty,
                limit_price,
                reduce_only,
            },
            BasisCoreAction::ExitPairIoc {
                direction_primary_buy,
                mut qty,
                mut primary_limit_px,
                hedge_limit_px,
                timed_out,
            } => {
                if !timed_out && self.config.min_protective_close_margin_bps > 0.0 {
                    let levels = if direction_primary_buy {
                        &p_book.asks
                    } else {
                        &p_book.bids
                    };
                    let hedge_touch = if direction_primary_buy {
                        h_book.bid_px
                    } else {
                        h_book.ask_px
                    };
                    if let Some(sol) = crate::strategy::lots::binary_search_protective_close_limit(
                        crate::strategy::lots::ProtectiveCloseSearchInput {
                            primary_is_buy_to_close: direction_primary_buy,
                            target_qty: qty,
                            step_size: self.constraints.arcus_step_size,
                            tick_size: Decimal::new(1, 6),
                            hedge_leg_px: hedge_touch,
                            primary_l2_levels: levels,
                            roundtrip_fee_bps: self.config.arcus_exit_fee_bps
                                + self.config.hl_exit_fee_bps,
                            min_preserved_margin_bps: self.config.min_protective_close_margin_bps,
                        },
                    ) {
                        let leg_c = self.constraints.to_basis_leg_constraints();
                        qty = crate::strategy::basis_core::quantize_shared_step_qty(
                            qty.min(sol.executable_qty),
                            leg_c.primary_step_size,
                            leg_c.hedge_step_size,
                        )
                        .unwrap_or(Decimal::ZERO);
                        primary_limit_px = if direction_primary_buy {
                            primary_limit_px.min(sol.protective_limit_px)
                        } else {
                            primary_limit_px.max(sol.protective_limit_px)
                        };
                        if let Err(reason) = self.core.validate_exit_qty(
                            qty,
                            (&p_book, &h_book),
                            direction_primary_buy,
                            (primary_limit_px, hedge_limit_px),
                        ) {
                            self.core.clear_undispatched_in_flight();
                            return BasisAction::Hold { reason };
                        }
                    } else {
                        self.core.reconcile_positions(
                            self.core.inv_primary(),
                            self.core.inv_hedge(),
                            arc.receipt_ms,
                            xyz_rx_ms,
                            now_ms,
                        );
                        return BasisAction::Hold {
                            reason: "protective_close_margin_unmet",
                        };
                    }
                }
                BasisAction::ExitPairIoc {
                    direction_arcus_buy: direction_primary_buy,
                    qty,
                    arcus_limit_px: primary_limit_px,
                    xyz_limit_px: hedge_limit_px,
                    timed_out,
                }
            }
            BasisCoreAction::EnterPairIoc {
                direction_primary_buy,
                mut qty,
                primary_limit_px,
                hedge_limit_px,
                raw_edge_bp,
                req_edge_bp,
                brake_scale,
            } => {
                if let Some(dyn_cap) = self.dynamic_max_notional_override_usd {
                    if !dyn_cap.is_finite() || dyn_cap <= 0.0 {
                        self.core.reconcile_positions(
                            self.core.inv_primary(),
                            self.core.inv_hedge(),
                            arc.receipt_ms,
                            xyz_rx_ms,
                            now_ms,
                        );
                        return BasisAction::Hold {
                            reason: "dynamic_equity_cap_zero_exit_only",
                        };
                    }
                    let ref_px = primary_limit_px.max(hedge_limit_px).to_f64().unwrap_or(0.0);
                    let open_qty = self
                        .core
                        .inv_primary()
                        .abs()
                        .max(self.core.inv_hedge().abs());
                    let open_usd = open_qty.to_f64().unwrap_or(0.0) * ref_px;
                    let remaining_usd = (dyn_cap - open_usd).max(0.0);
                    let max_dyn_raw = if ref_px > 0.0 {
                        Decimal::from_f64_retain(remaining_usd / ref_px).unwrap_or(Decimal::ZERO)
                    } else {
                        Decimal::ZERO
                    };
                    let leg_c = self.constraints.to_basis_leg_constraints();
                    let max_dyn_qty = crate::strategy::basis_core::quantize_shared_step_qty(
                        max_dyn_raw,
                        leg_c.primary_step_size,
                        leg_c.hedge_step_size,
                    )
                    .unwrap_or(Decimal::ZERO);
                    qty = qty.min(max_dyn_qty);
                    if !self.core.entry_qty_ok(
                        qty,
                        (&p_book, &h_book),
                        direction_primary_buy,
                        (primary_limit_px, hedge_limit_px),
                    ) {
                        self.core.reconcile_positions(
                            self.core.inv_primary(),
                            self.core.inv_hedge(),
                            arc.receipt_ms,
                            xyz_rx_ms,
                            now_ms,
                        );
                        return BasisAction::Hold {
                            reason: "dynamic_equity_cap_reached",
                        };
                    }
                }
                BasisAction::EnterPairIoc {
                    direction_arcus_buy: direction_primary_buy,
                    qty,
                    arcus_limit_px: primary_limit_px,
                    xyz_limit_px: hedge_limit_px,
                    raw_edge_bp,
                    req_edge_bp,
                    brake_scale,
                }
            }
        }
    }
}

const ARCUS_CLOCK_SKEW_US: u64 = 5_000_000;

fn arcus_sides_match(a: ArcusSide, b: ArcusSide) -> bool {
    matches!(
        (a, b),
        (ArcusSide::Buy, ArcusSide::Buy) | (ArcusSide::Sell, ArcusSide::Sell)
    )
}

fn find_unique_hl_position<'a>(
    state: &'a HlAccountState,
    coin: &str,
) -> Result<Option<(&'a crate::exchanges::hyperliquid::Position, Decimal)>> {
    ensure!(
        state.time > 0,
        "Hyperliquid clearinghouse state missing positive watermark time for {coin}"
    );
    crate::exchanges::hyperliquid::find_unique_hl_position_row(&state.asset_positions, coin)
}

/// Strict Hyperliquid HIP-3/Core position parser: fails closed on stale timestamp,
/// duplicate coin entries, or malformed `szi` rather than defaulting to zero.
pub fn parse_hl_market_position(state: &HlAccountState, coin: &str) -> Result<Decimal> {
    Ok(find_unique_hl_position(state, coin)?.map_or(Decimal::ZERO, |(_, size)| size))
}

/// Parses reported Hyperliquid liquidation price for `coin` when non-flat, leaving
/// absent or null exchange values explicitly unknown (`Ok(None)`).
pub fn parse_hl_market_liquidation_px(
    state: &HlAccountState,
    coin: &str,
) -> Result<Option<Decimal>> {
    let Some((pos, size)) = find_unique_hl_position(state, coin)? else {
        return Ok(None);
    };
    if size.is_zero() {
        return Ok(None);
    }
    let Some(raw) = pos.liquidation_px.as_deref() else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return Ok(None);
    }
    let px: Decimal = trimmed
        .parse()
        .with_context(|| format!("malformed Hyperliquid liquidationPx {raw:?} for {coin}"))?;
    ensure!(
        px > Decimal::ZERO,
        "non-positive Hyperliquid liquidationPx {px} for {coin}"
    );
    Ok(Some(px))
}

/// Computes unsigned buffer in bps between `mid` and `liq_px`, returning `Some(0.0)`
/// if already across liquidation and `None` when flat or `liq_px` is unknown.
pub fn liquidation_distance_bps(
    position: Decimal,
    mid: Decimal,
    liq_px: Option<Decimal>,
) -> Option<f64> {
    if position.is_zero() || mid <= Decimal::ZERO {
        return None;
    }
    let liq = liq_px?;
    if liq <= Decimal::ZERO {
        return None;
    }
    if (position.is_sign_positive() && mid <= liq) || (position.is_sign_negative() && mid >= liq) {
        return Some(0.0);
    }
    let dist = ((mid - liq).abs() / mid) * Decimal::from(10_000_u32);
    dist.to_f64().filter(|v| v.is_finite() && *v >= 0.0)
}

/// Evaluates `ARB-IMP-10` tail risk for the live Hyperliquid hedge leg using
/// authoritative clearinghouse equity, margin used, and liquidation buffer distance.
pub fn evaluate_hl_basis_tail_risk(
    now_ms: u64,
    hl_equity_usd: f64,
    hl_margin_used_usd: f64,
    hl_liq_distance_bps: Option<f64>,
    cfg: &TailRiskConfig,
) -> Result<TailRiskAssessment> {
    let snapshot = hl_margin_snapshot(hl_equity_usd, hl_margin_used_usd, hl_liq_distance_bps);
    evaluate_tail_risk(now_ms, &[snapshot], &[], cfg)
}

/// Constructs the [`VenueMarginSnapshot`] for Hyperliquid (`USDC` collateral).
pub fn hl_margin_snapshot(
    hl_equity_usd: f64,
    hl_margin_used_usd: f64,
    hl_liq_distance_bps: Option<f64>,
) -> VenueMarginSnapshot {
    VenueMarginSnapshot {
        venue: "hyperliquid".into(),
        collateral_asset: "USDC".into(),
        equity_usd: hl_equity_usd,
        margin_used_usd: hl_margin_used_usd,
        liquidation_distance_bps: hl_liq_distance_bps,
        adl_level: AdlRiskLevel::Low,
    }
}

/// Constructs the [`VenueMarginSnapshot`] for Arcus (`USDG` settlement collateral).
pub fn arcus_margin_snapshot(
    arc_equity_usd: f64,
    arc_margin_used_usd: f64,
    arc_liq_distance_bps: Option<f64>,
) -> VenueMarginSnapshot {
    VenueMarginSnapshot {
        venue: "arcus".into(),
        collateral_asset: "USDG".into(),
        equity_usd: arc_equity_usd,
        margin_used_usd: arc_margin_used_usd,
        liquidation_distance_bps: arc_liq_distance_bps,
        adl_level: AdlRiskLevel::Low,
    }
}

/// Authorizes the cross-stablecoin `("USDG", "USDC")` hedge pair for Arcus (`USDG`)
/// <-> Hyperliquid (`USDC`) while keeping depeg tail-risk controls active.
pub fn arcus_xyz_cross_stablecoin_policy(tail_risk: TailRiskConfig) -> CrossStablecoinHedgePolicy {
    CrossStablecoinHedgePolicy {
        allowed_pairs: vec![("USDG".into(), "USDC".into())],
        tail_risk,
        min_fresh_peg_sources_per_asset: MIN_CROSS_STABLECOIN_PEG_SOURCES,
    }
}

/// Validates Arcus (`USDG`) <-> Hyperliquid (`USDC`) execution topology under
/// [`CrossStablecoinHedgePolicy`] for offline config checks and preflight gating.
pub fn evaluate_arcus_xyz_topology_check(
    arc_cap: &VenueExecutionCapability,
    hl_cap: &VenueExecutionCapability,
    dual_taker_required: bool,
    now_ms: u64,
    tail_risk: &TailRiskConfig,
) -> Result<CrossStablecoinTopologyEvaluation> {
    let venues = [
        arcus_margin_snapshot(1_000.0, 0.0, None),
        hl_margin_snapshot(1_000.0, 0.0, None),
    ];
    let pegs = [
        StablecoinPegSample {
            asset: "USDG".into(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        StablecoinPegSample {
            asset: "USDG".into(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        StablecoinPegSample {
            asset: "USDC".into(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        StablecoinPegSample {
            asset: "USDC".into(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
    ];
    let policy = arcus_xyz_cross_stablecoin_policy(tail_risk.clone());
    select_execution_topology_with_policy(
        arc_cap,
        hl_cap,
        dual_taker_required,
        now_ms,
        &venues,
        &pegs,
        &policy,
    )
}

/// Input for [`ArcusXyzBasisEngine::on_books_with_regime`] and [`ArcusXyzBasisEngine::on_books_with_context`].
#[derive(Clone, Copy)]
pub struct ArcusXyzBooksInput<'a> {
    pub now_ms: u64,
    pub arc: &'a ArcusBookSnapshot,
    pub xyz: &'a ValidatedBook,
    pub xyz_rx_ms: u64,
    pub daily_loss: &'a DailyLossGuard,
    pub cancel_lease_ok: bool,
    pub reference_oracle_px: Option<Decimal>,
    pub regime: SessionRegime,
}

/// Snapshot input for [`evaluate_arcus_xyz_cross_stablecoin_tail_risk`].
#[derive(Debug, Clone, Copy)]
pub struct CrossStablecoinTailRiskInput<'a> {
    pub arc_cap: &'a VenueExecutionCapability,
    pub hl_cap: &'a VenueExecutionCapability,
    pub dual_taker_required: bool,
    pub now_ms: u64,
    pub arc_equity_usd: f64,
    pub arc_margin_used_usd: f64,
    pub hl_equity_usd: f64,
    pub hl_margin_used_usd: f64,
    pub hl_liq_distance_bps: Option<f64>,
    pub pegs: &'a [StablecoinPegSample],
    pub tail_risk: &'a TailRiskConfig,
}

/// Evaluates Arcus (`USDG`) <-> Hyperliquid (`USDC`) topology and cross-stablecoin
/// depeg tail risk from live venue snapshots and multi-source peg observations.
pub fn evaluate_arcus_xyz_cross_stablecoin_tail_risk(
    inp: CrossStablecoinTailRiskInput<'_>,
) -> Result<CrossStablecoinTopologyEvaluation> {
    let venues = [
        arcus_margin_snapshot(inp.arc_equity_usd, inp.arc_margin_used_usd, None),
        hl_margin_snapshot(
            inp.hl_equity_usd,
            inp.hl_margin_used_usd,
            inp.hl_liq_distance_bps,
        ),
    ];
    let policy = arcus_xyz_cross_stablecoin_policy(inp.tail_risk.clone());
    select_execution_topology_with_policy(
        inp.arc_cap,
        inp.hl_cap,
        inp.dual_taker_required,
        inp.now_ms,
        &venues,
        inp.pegs,
        &policy,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlSubmitOutcome {
    FilledAck {
        order_id: u64,
        total_size: Decimal,
        average_price: Decimal,
    },
    CanceledAck,
    DefinitiveRejected {
        reason: String,
    },
    UnexpectedResting {
        order_id: u64,
    },
    Ambiguous {
        reason: String,
    },
}

pub fn classify_hl_submit(
    res: &Result<Vec<HlExecutionStatus>>,
    planned_qty: Decimal,
) -> HlSubmitOutcome {
    match res {
        Ok(statuses) => match statuses.as_slice() {
            [
                HlExecutionStatus::Filled {
                    order_id,
                    total_size,
                    average_price,
                },
            ] => {
                if *total_size > Decimal::ZERO
                    && *total_size <= planned_qty
                    && *average_price > Decimal::ZERO
                {
                    HlSubmitOutcome::FilledAck {
                        order_id: *order_id,
                        total_size: *total_size,
                        average_price: *average_price,
                    }
                } else {
                    HlSubmitOutcome::Ambiguous {
                        reason: format!(
                            "invalid filled ack size={total_size} avg_px={average_price} planned={planned_qty}"
                        ),
                    }
                }
            }
            [HlExecutionStatus::Canceled] => HlSubmitOutcome::CanceledAck,
            [HlExecutionStatus::Rejected { reason }] => HlSubmitOutcome::DefinitiveRejected {
                reason: reason.clone(),
            },
            [HlExecutionStatus::Resting { order_id }] => HlSubmitOutcome::UnexpectedResting {
                order_id: *order_id,
            },
            [] => HlSubmitOutcome::Ambiguous {
                reason: "empty Hyperliquid execution status list".into(),
            },
            many => HlSubmitOutcome::Ambiguous {
                reason: format!("unexpected {} Hyperliquid execution statuses", many.len()),
            },
        },
        Err(err) => {
            if let Some(HlSubmissionError::Rejected(reason)) =
                err.downcast_ref::<HlSubmissionError>()
            {
                HlSubmitOutcome::DefinitiveRejected {
                    reason: reason.clone(),
                }
            } else {
                HlSubmitOutcome::Ambiguous {
                    reason: err.to_string(),
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct HlLegIntent {
    pub cloid: String,
    pub coin: String,
    pub is_buy: bool,
    pub qty: Decimal,
    pub limit_price: Decimal,
    pub sent_at_ms: u64,
    pub prev_inv_xyz: Decimal,
}

#[derive(Debug, Clone)]
pub struct ArcusLegIntent {
    pub market_id: u16,
    pub client_id: String,
    pub side: ArcusSide,
    pub qty: Decimal,
    pub limit_price: Decimal,
    pub sent_at_us: u64,
    pub prev_inv_arc: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArcusSubmitOutcome {
    GatewayAccepted {
        http_status: u16,
        order_id: Option<String>,
    },
    GatewayRejected {
        order_id: Option<String>,
        reason: String,
    },
    HardRejected {
        reason: String,
    },
    Ambiguous {
        reason: String,
    },
}

pub fn classify_arcus_submit(
    res: &Result<ArcusOrderReceipt>,
    expected_client_id: &str,
) -> ArcusSubmitOutcome {
    match res {
        Ok(receipt) => {
            if let Some(cid) = receipt.client_id.as_deref()
                && cid != expected_client_id
            {
                return ArcusSubmitOutcome::Ambiguous {
                    reason: format!(
                        "Arcus receipt client_id {cid:?} mismatches expected {expected_client_id:?}"
                    ),
                };
            }
            if receipt.rejection_reason.is_some() || receipt.status.eq_ignore_ascii_case("rejected")
            {
                ArcusSubmitOutcome::GatewayRejected {
                    order_id: receipt.order_id.clone(),
                    reason: receipt
                        .rejection_reason
                        .clone()
                        .unwrap_or_else(|| receipt.status.clone()),
                }
            } else {
                ArcusSubmitOutcome::GatewayAccepted {
                    http_status: receipt.http_status,
                    order_id: receipt.order_id.clone(),
                }
            }
        }
        Err(err) => {
            if let Some(ArcusExecutionError::Rejected {
                status, message, ..
            }) = err.downcast_ref::<ArcusExecutionError>()
            {
                ArcusSubmitOutcome::HardRejected {
                    reason: format!("HTTP {status}: {message}"),
                }
            } else {
                ArcusSubmitOutcome::Ambiguous {
                    reason: err.to_string(),
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedLegTerminal {
    /// Signed fees on verified Arcus trades in the market quote currency.
    pub arcus_fee_quote: Option<Decimal>,
    pub status: String,
    pub filled_qty: Decimal,
    pub avg_price: Option<Decimal>,
    pub terminal_at_ms: Option<u64>,
    pub account_time_ms: Option<u64>,
}

/// Authoritative Hyperliquid leg verifier: requires client ID status proof and
/// clearinghouse watermark coverage (`hl_account_time_ms >= terminal_at_ms`),
/// never trusting bare `Resting` or `submit_err` position diffs alone.
pub fn verify_hl_leg_terminal(
    intent: &HlLegIntent,
    submit: &HlSubmitOutcome,
    lookup: &HlOrderLookup,
    open_orders: &[HlOpenOrder],
    inv_xyz: Decimal,
    hl_account_time_ms: u64,
) -> Result<Option<VerifiedLegTerminal>> {
    if let HlSubmitOutcome::UnexpectedResting { order_id } = submit {
        bail!(
            "hyperliquid IOC cloid {} unexpectedly rested as order {order_id}",
            intent.cloid
        );
    }
    let expected_oid = match submit {
        HlSubmitOutcome::FilledAck { order_id, .. } => Some(*order_id),
        _ => None,
    };
    let lookup_oid = match lookup {
        HlOrderLookup::Found(located) => Some(located.order.oid),
        HlOrderLookup::Unknown => None,
    };
    if open_orders.iter().any(|o| {
        o.cloid.as_deref() == Some(intent.cloid.as_str())
            || expected_oid == Some(o.oid)
            || lookup_oid == Some(o.oid)
    }) {
        bail!(
            "hyperliquid IOC cloid {} is still open in open_orders",
            intent.cloid
        );
    }
    match lookup {
        HlOrderLookup::Found(located) => {
            let outcome = classify_lookup(
                &IocIdentity {
                    cloid: &intent.cloid,
                    coin: &intent.coin,
                    is_buy: intent.is_buy,
                    size: intent.qty,
                    limit_price: intent.limit_price,
                    sent_at_ms: intent.sent_at_ms,
                },
                located,
            )?;
            let (at_ms, filled) = match outcome {
                LookupOutcome::Open { oid } => {
                    bail!(
                        "hyperliquid IOC cloid {} returned non-terminal open status (oid={oid})",
                        intent.cloid
                    );
                }
                LookupOutcome::Terminal { at_ms, filled } => (at_ms, filled),
            };
            let avg_price = match submit {
                HlSubmitOutcome::FilledAck {
                    order_id,
                    total_size,
                    average_price,
                } => {
                    ensure!(
                        *order_id == located.order.oid,
                        "Hyperliquid filled acknowledgement order ID differs from terminal lookup"
                    );
                    ensure!(
                        filled == *total_size,
                        "hyperliquid cloid {} lookup fill {filled} disagrees with filled ack {total_size}",
                        intent.cloid
                    );
                    ensure!(
                        *average_price > Decimal::ZERO,
                        "hyperliquid cloid {} filled ack has non-positive avg_price {average_price}",
                        intent.cloid
                    );
                    let within_limit = if intent.is_buy {
                        *average_price <= intent.limit_price
                    } else {
                        *average_price >= intent.limit_price
                    };
                    ensure!(
                        within_limit,
                        "hyperliquid cloid {} filled ack avg_price {average_price} exceeded journaled IOC limit {}",
                        intent.cloid,
                        intent.limit_price
                    );
                    Some(*average_price)
                }
                HlSubmitOutcome::CanceledAck | HlSubmitOutcome::DefinitiveRejected { .. } => {
                    ensure!(
                        filled == Decimal::ZERO,
                        "hyperliquid cloid {} rejected/canceled ack conflicts with lookup fill {filled}",
                        intent.cloid
                    );
                    None
                }
                HlSubmitOutcome::Ambiguous { .. } => None,
                HlSubmitOutcome::UnexpectedResting { .. } => unreachable!(),
            };
            let Some(confirmed_fill) = account_confirmed_fill(
                intent.is_buy,
                intent.prev_inv_xyz,
                intent.qty,
                at_ms,
                filled,
                inv_xyz,
                hl_account_time_ms,
            )?
            else {
                return Ok(None);
            };
            Ok(Some(VerifiedLegTerminal {
                arcus_fee_quote: None,
                status: located.status.clone(),
                filled_qty: confirmed_fill,
                avg_price,
                terminal_at_ms: Some(at_ms),
                account_time_ms: Some(hl_account_time_ms),
            }))
        }
        HlOrderLookup::Unknown => match submit {
            HlSubmitOutcome::DefinitiveRejected { .. } => {
                if hl_account_time_ms < intent.sent_at_ms.saturating_sub(LOOKUP_SKEW_MS) {
                    return Ok(None);
                }
                ensure!(
                    inv_xyz == intent.prev_inv_xyz,
                    "hyperliquid definitive reject for {} has unexpected position shift ({} -> {inv_xyz})",
                    intent.cloid,
                    intent.prev_inv_xyz
                );
                Ok(Some(VerifiedLegTerminal {
                    arcus_fee_quote: None,
                    status: "rejected".into(),
                    filled_qty: Decimal::ZERO,
                    avg_price: None,
                    terminal_at_ms: Some(intent.sent_at_ms),
                    account_time_ms: Some(hl_account_time_ms),
                }))
            }
            HlSubmitOutcome::FilledAck { .. }
            | HlSubmitOutcome::CanceledAck
            | HlSubmitOutcome::Ambiguous { .. } => Ok(None),
            HlSubmitOutcome::UnexpectedResting { .. } => unreachable!(),
        },
    }
}

fn is_arcus_order_open_status(norm_status: &str) -> bool {
    matches!(
        norm_status,
        "open" | "new" | "pending" | "accepted" | "partially_filled"
    )
}

enum ArcusOrderMatch<'a> {
    None,
    PendingPropagation,
    Matched(&'a ArcusOrder),
}

fn validate_matching_arcus_order_pair(
    intent: &ArcusLegIntent,
    prev: &ArcusOrder,
    hist: &ArcusOrder,
) -> Result<bool> {
    ensure!(
        prev.order_id == hist.order_id,
        "conflicting Arcus order_ids ({} vs {}) for client_id {}",
        prev.order_id,
        hist.order_id,
        intent.client_id
    );
    ensure!(
        arcus_sides_match(prev.side, hist.side)
            && prev.price == hist.price
            && prev.original_size == hist.original_size,
        "conflicting Arcus order attributes for {}",
        prev.order_id
    );
    let prev_status = prev.status.trim().to_ascii_lowercase();
    let hist_status = hist.status.trim().to_ascii_lowercase();
    if is_arcus_order_open_status(&prev_status) || is_arcus_order_open_status(&hist_status) {
        return Ok(true);
    }
    ensure!(
        prev_status == hist_status && prev.remaining_size == hist.remaining_size,
        "conflicting terminal Arcus order state for {}",
        prev.order_id
    );
    Ok(false)
}

fn arcus_order_matches_intent<'a>(
    intent: &ArcusLegIntent,
    expected_oid: Option<&str>,
    direct_order: Option<&'a ArcusOrder>,
    order_history: &'a [ArcusOrder],
) -> Result<ArcusOrderMatch<'a>> {
    // Resolve the OID before filtering. A history row without a CID can
    // precede the row that binds its OID to this intent.
    let cid = Some(intent.client_id.as_str());
    let Some(chosen) = direct_order.or_else(|| {
        order_history
            .iter()
            .find(|o| o.client_id.as_deref() == cid || Some(o.order_id.as_str()) == expected_oid)
    }) else {
        return Ok(ArcusOrderMatch::None);
    };
    let oid = expected_oid.unwrap_or(&chosen.order_id);
    let history = order_history
        .iter()
        .filter(|o| o.client_id.as_deref() == cid || o.order_id == oid);
    let mut pending_propagation = false;
    for order in direct_order.into_iter().chain(history) {
        ensure!(
            order.market_id == intent.market_id
                && order
                    .client_id
                    .as_deref()
                    .is_none_or(|c| c == intent.client_id)
                && order.order_id == oid,
            "Arcus order disagrees with journaled intent"
        );
        // A transitional row cannot be hidden behind an otherwise identical cancel.
        // The live verifier treats conflicting evidence as fatal across polling rounds.
        ensure!(
            crate::exchanges::arcus::order_reason_consistent(
                &order.status,
                order.cancel_reason.as_deref()
            ),
            "conflicting Arcus cancellation evidence (transitional or unrecognized)"
        );
        if !std::ptr::eq(order, chosen) {
            pending_propagation |= validate_matching_arcus_order_pair(intent, chosen, order)?;
        }
    }
    if pending_propagation {
        Ok(ArcusOrderMatch::PendingPropagation)
    } else {
        Ok(ArcusOrderMatch::Matched(chosen))
    }
}

/// Authoritative Arcus leg verifier: HTTP 202 `GatewayAccepted` alone is never terminal.
/// Requires open-orders exclusion, terminal `Order` identity match, deduped fills parity,
/// and exact `inv_arc` inventory parity.
pub fn verify_arcus_leg_terminal(
    intent: &ArcusLegIntent,
    submit: &ArcusSubmitOutcome,
    direct_order: Option<&ArcusOrder>,
    open_orders: &[ArcusOrder],
    order_history: &[ArcusOrder],
    fills: &[ArcusFill],
    inv_arc: Decimal,
) -> Result<Option<VerifiedLegTerminal>> {
    let expected_oid = match submit {
        ArcusSubmitOutcome::GatewayAccepted { order_id, .. }
        | ArcusSubmitOutcome::GatewayRejected { order_id, .. } => order_id.as_deref(),
        ArcusSubmitOutcome::HardRejected { .. } | ArcusSubmitOutcome::Ambiguous { .. } => None,
    };
    let order_match =
        arcus_order_matches_intent(intent, expected_oid, direct_order, order_history)?;
    let known_oid = match &order_match {
        ArcusOrderMatch::Matched(order) => Some(order.order_id.as_str()),
        _ => expected_oid,
    };

    for o in open_orders {
        let matches = o.client_id.as_deref() == Some(intent.client_id.as_str())
            || known_oid.is_some_and(|id| o.order_id == id);
        if matches {
            ensure!(
                o.market_id == intent.market_id
                    && o.client_id
                        .as_deref()
                        .is_none_or(|cid| cid == intent.client_id)
                    && known_oid.is_none_or(|id| o.order_id == id),
                "Arcus open order {} disagrees with journaled intent",
                o.order_id
            );
            return Ok(None);
        }
    }

    let order = match order_match {
        ArcusOrderMatch::Matched(order) => order,
        ArcusOrderMatch::PendingPropagation => return Ok(None),
        ArcusOrderMatch::None => {
            return match submit {
                ArcusSubmitOutcome::HardRejected { .. }
                | ArcusSubmitOutcome::GatewayRejected { .. } => {
                    let any_fill = fills.iter().any(|f| {
                        f.client_id.as_deref() == Some(intent.client_id.as_str())
                            || expected_oid.is_some_and(|eid| f.order_id == eid)
                    });
                    ensure!(
                        !any_fill,
                        "Arcus rejected intent {} unexpectedly matched a fill",
                        intent.client_id
                    );
                    ensure!(
                        inv_arc == intent.prev_inv_arc,
                        "Arcus rejected intent {} shifted inventory ({} -> {inv_arc})",
                        intent.client_id,
                        intent.prev_inv_arc
                    );
                    Ok(Some(VerifiedLegTerminal {
                        arcus_fee_quote: Some(Decimal::ZERO),
                        status: "rejected".into(),
                        filled_qty: Decimal::ZERO,
                        avg_price: None,
                        terminal_at_ms: Some(intent.sent_at_us / 1_000),
                        account_time_ms: None,
                    }))
                }
                ArcusSubmitOutcome::GatewayAccepted { .. }
                | ArcusSubmitOutcome::Ambiguous { .. } => Ok(None),
            };
        }
    };

    ensure!(
        order.market_id == intent.market_id && arcus_sides_match(order.side, intent.side),
        "Arcus order {} disagrees with journaled market/side",
        order.order_id
    );
    ensure!(
        order.price == intent.limit_price && order.original_size == intent.qty,
        "Arcus order {} disagrees with journaled price/size",
        order.order_id
    );
    if let Some(cid) = order.client_id.as_deref() {
        ensure!(
            cid == intent.client_id,
            "Arcus order {} client_id {cid:?} disagrees with {}",
            order.order_id,
            intent.client_id
        );
    }
    if let Some(eid) = expected_oid {
        ensure!(
            order.order_id == eid,
            "Arcus order_id {} disagrees with receipt {eid}",
            order.order_id
        );
    }
    ensure!(
        order.updated_at >= intent.sent_at_us.saturating_sub(ARCUS_CLOCK_SKEW_US),
        "Arcus order {} updated_at {} predates intent {}",
        order.order_id,
        order.updated_at,
        intent.sent_at_us
    );
    ensure!(
        order.remaining_size >= Decimal::ZERO && order.remaining_size <= order.original_size,
        "Arcus order {} has invalid remaining_size {}",
        order.order_id,
        order.remaining_size
    );

    let norm_status = order.status.trim().to_ascii_lowercase();
    let expected_filled = match norm_status.as_str() {
        "open" | "new" | "pending" | "accepted" | "partially_filled" => return Ok(None),
        "filled" => {
            ensure!(
                order.remaining_size == Decimal::ZERO,
                "Arcus filled order {} still has remaining_size {}",
                order.order_id,
                order.remaining_size
            );
            order.original_size
        }
        "canceled" | "cancelled" | "expired" | "ioc_canceled" => {
            order.original_size - order.remaining_size
        }
        "rejected" => {
            ensure!(
                order.remaining_size == order.original_size,
                "Arcus rejected order {} has partial remaining_size {}",
                order.order_id,
                order.remaining_size
            );
            Decimal::ZERO
        }
        other => bail!(
            "unrecognized Arcus order {} status {other:?}",
            order.order_id
        ),
    };

    let (fills_qty, fills_notional, fee_quote) = fills::order_fill_totals(intent, order, fills)?;

    ensure!(
        fills_qty <= expected_filled,
        "Arcus fills sum {fills_qty} exceeds order {} filled {expected_filled}",
        order.order_id
    );
    if fills_qty < expected_filled {
        return Ok(None);
    }

    let pos_delta = match intent.side {
        ArcusSide::Buy => inv_arc.checked_sub(intent.prev_inv_arc),
        ArcusSide::Sell => intent.prev_inv_arc.checked_sub(inv_arc),
    }
    .context("Arcus inventory delta overflow")?;
    if pos_delta != expected_filled {
        return Ok(None);
    }

    let avg_price = if fills_qty > Decimal::ZERO {
        Some(
            fills_notional
                .checked_div(fills_qty)
                .context("Arcus average fill price overflow")?,
        )
    } else {
        None
    };
    Ok(Some(VerifiedLegTerminal {
        arcus_fee_quote: Some(fee_quote),
        status: norm_status,
        filled_qty: expected_filled,
        avg_price,
        terminal_at_ms: Some(order.updated_at / 1_000),
        account_time_ms: None,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownDisposition {
    Clean,
    ResidualPosition {
        inv_arc: Decimal,
        inv_xyz: Decimal,
    },
    OpenOrdersRemaining {
        open_orders_arcus: usize,
        open_orders_hl: usize,
        inv_arc: Option<Decimal>,
        inv_xyz: Option<Decimal>,
    },
    CancelUnknown {
        cancel_ok: bool,
        open_orders_arcus: Option<usize>,
        open_orders_hl: Option<usize>,
        inv_arc: Option<Decimal>,
        inv_xyz: Option<Decimal>,
        detail: String,
    },
}

pub fn classify_shutdown(
    cancel_ok: bool,
    open_orders: Result<(usize, usize)>,
    reconciled: Result<(Decimal, Decimal)>,
) -> ShutdownDisposition {
    let open = open_orders.map_err(|err| err.to_string());
    let pos = reconciled.map_err(|err| err.to_string());
    let (Ok(&(open_arc, open_hl)), Ok(&(inv_a, inv_x)), true) =
        (open.as_ref(), pos.as_ref(), cancel_ok)
    else {
        let mut details = Vec::new();
        if !cancel_ok {
            details.push("arcus_cancel_all_failed".to_owned());
        }
        if let Err(err) = &open {
            details.push(format!("open_orders_err={err}"));
        }
        if let Err(err) = &pos {
            details.push(format!("reconcile_err={err}"));
        }
        return ShutdownDisposition::CancelUnknown {
            cancel_ok,
            open_orders_arcus: open.as_ref().ok().map(|counts| counts.0),
            open_orders_hl: open.as_ref().ok().map(|counts| counts.1),
            inv_arc: pos.as_ref().ok().map(|inv| inv.0),
            inv_xyz: pos.as_ref().ok().map(|inv| inv.1),
            detail: details.join("; "),
        };
    };
    if open_arc > 0 || open_hl > 0 {
        return ShutdownDisposition::OpenOrdersRemaining {
            open_orders_arcus: open_arc,
            open_orders_hl: open_hl,
            inv_arc: Some(inv_a),
            inv_xyz: Some(inv_x),
        };
    }
    if inv_a != Decimal::ZERO || inv_x != Decimal::ZERO {
        return ShutdownDisposition::ResidualPosition {
            inv_arc: inv_a,
            inv_xyz: inv_x,
        };
    }
    ShutdownDisposition::Clean
}

mod opt_decimal_str {
    use rust_decimal::Decimal;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(
        value: &Option<Decimal>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(dec) => serializer.serialize_some(&dec.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> std::result::Result<Option<Decimal>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = Option::<String>::deserialize(deserializer)?;
        opt.map(|s| Decimal::from_str_exact(s.trim()).map_err(serde::de::Error::custom))
            .transpose()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BasisJournalEvent {
    SessionStart {
        network: String,
        arcus_symbol: String,
        hl_coin: String,
        dry_run: bool,
        journal_ms: u64,
    },
    IntentOpen {
        intent_id: String,
        kind: String,
        arcus_client_id: Option<String>,
        hl_cloid: Option<String>,
        #[serde(with = "rust_decimal::serde::str")]
        qty: Decimal,
        journal_ms: u64,
    },
    IntentNotSent {
        intent_id: String,
        journal_ms: u64,
    },
    IntentTerminal {
        intent_id: String,
        status: String,
        #[serde(with = "rust_decimal::serde::str")]
        inv_arc: Decimal,
        #[serde(with = "rust_decimal::serde::str")]
        inv_xyz: Decimal,
        journal_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arcus_status: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_decimal_str"
        )]
        arcus_filled_qty: Option<Decimal>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hl_status: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_decimal_str"
        )]
        hl_filled_qty: Option<Decimal>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hl_terminal_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hl_account_time_ms: Option<u64>,
    },
    CleanShutdown {
        journal_ms: u64,
    },
    ShutdownUnverified {
        reason: String,
        cancel_ok: bool,
        open_orders_arcus: Option<usize>,
        open_orders_hl: Option<usize>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_decimal_str"
        )]
        inv_arc: Option<Decimal>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_decimal_str"
        )]
        inv_xyz: Option<Decimal>,
        journal_ms: u64,
    },
}

/// Decision for the second leg of a `SequentialBounded` pair execution cycle.
#[derive(Debug, Clone, PartialEq)]
pub enum SequentialLeg2Decision {
    /// First leg filled zero quantity: skip Leg 2 entirely to save hedge fees and rate budget.
    SkipHedgeZeroFirstFill,
    /// First leg filled `qty > 0` within recovery bounds: dispatch bounded IOC on Leg 2.
    DispatchBoundedHedge {
        hedge_venue: BasisVenue,
        hedge_is_buy: bool,
        qty: Decimal,
        hedge_limit_px: Decimal,
        projected_net_bps: f64,
    },
    /// First leg moved adversely or hedge crossed outside P&L bound: abort Leg 2 and flatten Leg 1.
    AbortAndFlattenLeg1 {
        flatten_venue: BasisVenue,
        flatten_is_buy: bool,
        qty: Decimal,
        flatten_limit_px: Decimal,
        adverse_move_bps: f64,
        projected_hedge_net_bps: f64,
        reason: String,
    },
}

/// Evaluate Leg 2 dispatch vs abort/flatten after Leg 1's authoritative fill in `SequentialBounded` mode.
pub fn plan_sequential_leg2(
    cfg: &ArcusXyzBasisConfig,
    leg_plan: &LegOrderPlan,
    leg1_filled_qty: Decimal,
    leg1_fill_px: Decimal,
    arc_snap: &ArcusBookSnapshot,
    hl_book: &ValidatedBook,
    elapsed_ms: i64,
) -> SequentialLeg2Decision {
    if leg1_filled_qty <= Decimal::ZERO {
        return SequentialLeg2Decision::SkipHedgeZeroFirstFill;
    }
    let (first_bid, first_ask, hedge_touch) = match leg_plan.first_leg {
        BasisVenue::Arcus => (
            arc_snap.bid_px,
            arc_snap.ask_px,
            if leg_plan.hedge_leg_is_buy {
                hl_book.bbo.ask
            } else {
                hl_book.bbo.bid
            },
        ),
        BasisVenue::Hyperliquid => (
            hl_book.bbo.bid,
            hl_book.bbo.ask,
            if leg_plan.hedge_leg_is_buy {
                arc_snap.ask_px
            } else {
                arc_snap.bid_px
            },
        ),
    };
    plan_sequential_leg2_at_touch(
        cfg,
        leg_plan,
        leg1_filled_qty,
        leg1_fill_px,
        (first_bid, first_ask),
        Some(hedge_touch),
        elapsed_ms,
    )
}

/// Perold (1988) / Kissell multi-leg Implementation Shortfall (IS) attribution components.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IsComponentKind {
    SignalToArrival,
    Leg1Slip,
    Leg2HedgeSlip,
    OrphanUnwindCost,
    ExplicitFees,
    FundingNet,
}

/// Single named IS cost/drag component (positive = cost, negative = price improvement).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct IsComponentAttribution {
    pub kind: IsComponentKind,
    pub bps: f64,
    pub usd: f64,
}

/// Inputs required to construct a per-intent Perold/Kissell IS attribution record.
#[derive(Debug, Clone)]
pub struct ImplementationShortfallInput {
    pub intent_id: String,
    pub execution_mode: BasisExecutionMode,
    pub direction_arcus_buy: bool,
    pub leg1_venue: BasisVenue,
    pub leg2_venue: BasisVenue,
    pub leg1_is_buy: bool,
    pub target_qty: Decimal,
    pub leg1_signal_px: Decimal,
    pub leg2_signal_px: Decimal,
    pub leg1_arrival_px: Decimal,
    pub leg2_arrival_px: Decimal,
    pub leg1_filled_qty: Decimal,
    pub leg1_fill_px: Option<Decimal>,
    pub leg2_filled_qty: Decimal,
    pub leg2_fill_px: Option<Decimal>,
    pub orphan_unwind_qty: Decimal,
    pub orphan_unwind_px: Option<Decimal>,
    pub leg1_fee_rate: f64,
    pub leg2_fee_rate: f64,
    pub orphan_unwind_fee_rate: f64,
    pub funding_net_usd: f64,
    pub signal_ts_ms: u64,
    pub arrival_ts_ms: u64,
    pub recorded_ms: u64,
}

/// Structured Perold/Kissell per-intent Implementation Shortfall (IS) and markout record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImplementationShortfallRecord {
    pub intent_id: String,
    pub execution_mode: BasisExecutionMode,
    pub direction_arcus_buy: bool,
    pub leg1_venue: BasisVenue,
    pub leg2_venue: BasisVenue,
    #[serde(with = "rust_decimal::serde::str")]
    pub target_qty: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub leg1_filled_qty: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub leg2_filled_qty: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub orphan_unwind_qty: Decimal,
    pub signal_ts_ms: u64,
    pub arrival_ts_ms: u64,
    pub signal_edge_bps: f64,
    pub signal_to_arrival_bps: f64,
    pub leg1_slip_bps: f64,
    pub leg2_hedge_slip_bps: f64,
    pub orphan_unwind_cost_bps: f64,
    pub explicit_fees_bps: f64,
    pub funding_net_bps: f64,
    pub total_shortfall_bps: f64,
    pub total_shortfall_usd: f64,
    pub markout_100ms_bps: Option<f64>,
    pub markout_500ms_bps: Option<f64>,
    pub markout_5000ms_bps: Option<f64>,
    pub components: [IsComponentAttribution; 6],
    pub recorded_ms: u64,
}

impl ImplementationShortfallRecord {
    /// Compute Perold/Kissell 6-component Implementation Shortfall attribution.
    ///
    /// Positive shortfall indicates execution drag/cost relative to the signal paper trade.
    pub fn compute(input: &ImplementationShortfallInput) -> Self {
        let s1 = if input.leg1_is_buy { 1.0 } else { -1.0 };
        let s2 = -s1;
        let q_target = input.target_qty.to_f64().unwrap_or(0.0).max(0.0);
        let q1 = input.leg1_filled_qty.to_f64().unwrap_or(0.0).max(0.0);
        let q2 = input.leg2_filled_qty.to_f64().unwrap_or(0.0).max(0.0);
        let q_unwind = input.orphan_unwind_qty.to_f64().unwrap_or(0.0).max(0.0);

        let p1_sig = input.leg1_signal_px.to_f64().unwrap_or(0.0);
        let p2_sig = input.leg2_signal_px.to_f64().unwrap_or(0.0);
        let p1_arr = input.leg1_arrival_px.to_f64().unwrap_or(p1_sig);
        let p2_arr = input.leg2_arrival_px.to_f64().unwrap_or(p2_sig);
        let p1_fill = input
            .leg1_fill_px
            .and_then(|d| d.to_f64())
            .unwrap_or(p1_arr);
        let p2_fill = input
            .leg2_fill_px
            .and_then(|d| d.to_f64())
            .unwrap_or(p2_arr);
        let p_unwind = input
            .orphan_unwind_px
            .and_then(|d| d.to_f64())
            .unwrap_or(p1_fill);

        let ref_notional_usd = if q_target > 0.0 && p1_sig > 0.0 {
            q_target * p1_sig
        } else if q1 > 0.0 && p1_fill > 0.0 {
            q1 * p1_fill
        } else {
            0.0
        };
        let to_bps = |usd: f64| -> f64 {
            if ref_notional_usd > 0.0 && usd.is_finite() {
                (usd / ref_notional_usd) * 10_000.0
            } else {
                0.0
            }
        };

        let signal_edge_bps = if p1_sig > 0.0 && p2_sig > 0.0 {
            if input.leg1_is_buy {
                ((p2_sig - p1_sig) / p1_sig) * 10_000.0
            } else {
                ((p1_sig - p2_sig) / p2_sig) * 10_000.0
            }
        } else {
            0.0
        };

        let signal_to_arrival_usd = q_target * (s1 * (p1_arr - p1_sig) + s2 * (p2_arr - p2_sig));
        let leg1_slip_usd = q1 * s1 * (p1_fill - p1_arr);
        let leg2_hedge_slip_usd = q2 * s2 * (p2_fill - p2_arr);
        let orphan_unwind_cost_usd = q_unwind * s1 * (p1_fill - p_unwind);
        let explicit_fees_usd = q1 * p1_fill * input.leg1_fee_rate.max(0.0)
            + q2 * p2_fill * input.leg2_fee_rate.max(0.0)
            + q_unwind * p_unwind * input.orphan_unwind_fee_rate.max(0.0);
        let funding_net_usd = if input.funding_net_usd.is_finite() {
            input.funding_net_usd
        } else {
            0.0
        };

        let signal_to_arrival_bps = to_bps(signal_to_arrival_usd);
        let leg1_slip_bps = to_bps(leg1_slip_usd);
        let leg2_hedge_slip_bps = to_bps(leg2_hedge_slip_usd);
        let orphan_unwind_cost_bps = to_bps(orphan_unwind_cost_usd);
        let explicit_fees_bps = to_bps(explicit_fees_usd);
        let funding_net_bps = to_bps(funding_net_usd);

        let total_shortfall_usd = signal_to_arrival_usd
            + leg1_slip_usd
            + leg2_hedge_slip_usd
            + orphan_unwind_cost_usd
            + explicit_fees_usd
            + funding_net_usd;
        let total_shortfall_bps = to_bps(total_shortfall_usd);

        let components = [
            IsComponentAttribution {
                kind: IsComponentKind::SignalToArrival,
                bps: signal_to_arrival_bps,
                usd: signal_to_arrival_usd,
            },
            IsComponentAttribution {
                kind: IsComponentKind::Leg1Slip,
                bps: leg1_slip_bps,
                usd: leg1_slip_usd,
            },
            IsComponentAttribution {
                kind: IsComponentKind::Leg2HedgeSlip,
                bps: leg2_hedge_slip_bps,
                usd: leg2_hedge_slip_usd,
            },
            IsComponentAttribution {
                kind: IsComponentKind::OrphanUnwindCost,
                bps: orphan_unwind_cost_bps,
                usd: orphan_unwind_cost_usd,
            },
            IsComponentAttribution {
                kind: IsComponentKind::ExplicitFees,
                bps: explicit_fees_bps,
                usd: explicit_fees_usd,
            },
            IsComponentAttribution {
                kind: IsComponentKind::FundingNet,
                bps: funding_net_bps,
                usd: funding_net_usd,
            },
        ];

        Self {
            intent_id: input.intent_id.clone(),
            execution_mode: input.execution_mode,
            direction_arcus_buy: input.direction_arcus_buy,
            leg1_venue: input.leg1_venue,
            leg2_venue: input.leg2_venue,
            target_qty: input.target_qty,
            leg1_filled_qty: input.leg1_filled_qty,
            leg2_filled_qty: input.leg2_filled_qty,
            orphan_unwind_qty: input.orphan_unwind_qty,
            signal_ts_ms: input.signal_ts_ms,
            arrival_ts_ms: input.arrival_ts_ms,
            signal_edge_bps,
            signal_to_arrival_bps,
            leg1_slip_bps,
            leg2_hedge_slip_bps,
            orphan_unwind_cost_bps,
            explicit_fees_bps,
            funding_net_bps,
            total_shortfall_bps,
            total_shortfall_usd,
            markout_100ms_bps: None,
            markout_500ms_bps: None,
            markout_5000ms_bps: None,
            components,
            recorded_ms: input.recorded_ms,
        }
    }

    /// Record realized post-trade markout (bps, positive = favorable mid drift after fill)
    /// at the given elapsed horizon (`100`, `500`, or `5000` ms buckets).
    pub fn record_markout(
        &mut self,
        horizon_ms: u64,
        leg1_is_buy: bool,
        leg1_fill_px: Option<Decimal>,
        leg2_fill_px: Option<Decimal>,
        leg1_post_mid: Decimal,
        leg2_post_mid: Decimal,
    ) -> Option<f64> {
        let s1 = if leg1_is_buy { 1.0 } else { -1.0 };
        let s2 = -s1;
        let m1 = match leg1_fill_px.and_then(|p| p.to_f64()) {
            Some(p1) if p1 > 0.0 && self.leg1_filled_qty > Decimal::ZERO => {
                let post1 = leg1_post_mid.to_f64().unwrap_or(p1);
                s1 * ((post1 - p1) / p1) * 10_000.0
            }
            _ => return None,
        };
        let m2 = match leg2_fill_px.and_then(|p| p.to_f64()) {
            Some(p2) if p2 > 0.0 && self.leg2_filled_qty > Decimal::ZERO => {
                let post2 = leg2_post_mid.to_f64().unwrap_or(p2);
                s2 * ((post2 - p2) / p2) * 10_000.0
            }
            _ => 0.0,
        };
        let markout_bps = m1 + m2;
        if horizon_ms >= 5_000 && self.markout_5000ms_bps.is_none() {
            self.markout_5000ms_bps = Some(markout_bps);
        } else if horizon_ms >= 500 && self.markout_500ms_bps.is_none() {
            self.markout_500ms_bps = Some(markout_bps);
        } else if horizon_ms >= 100 && self.markout_100ms_bps.is_none() {
            self.markout_100ms_bps = Some(markout_bps);
        }
        Some(markout_bps)
    }
}

/// Fail-closed intent durability log bridged to Wave 2 [`ExecutionJournal`].
///
/// Preserves the legacy [`BasisJournalEvent`] API while delegating persistence,
/// monotonic `session_epoch` allocation (`.epoch` sidecar), torn-tail checks,
/// unpaired `SessionStart` blocking, and `ShutdownUnverified` restart barriers
/// directly to [`ExecutionJournal`].
#[derive(Debug)]
pub struct BasisJournal {
    inner: Mutex<ExecutionJournal>,
}

/// Keep the returned descriptor alive for the entire writer session.
pub fn lock_state_file(path: &Path) -> Result<File> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(path)?;
    file.try_lock()
        .context("state is already in use or cannot be locked")?;
    File::open(parent)?.sync_all()?;
    Ok(file)
}

impl BasisJournal {
    pub fn open_and_check_restart(path: PathBuf) -> Result<Self> {
        let inner = ExecutionJournal::open_and_check_restart(&path)?;
        Ok(Self {
            inner: Mutex::new(inner),
        })
    }

    pub fn check_clean_restart(path: &Path) -> Result<()> {
        ExecutionJournal::check_clean_restart(path).map(|_| ())
    }

    pub fn check_clean_restart_summary(path: &Path) -> Result<JournalRestartSummary> {
        ExecutionJournal::check_clean_restart(path)
    }

    pub fn record_reconciled_recovery(
        path: &Path,
        proof: &ReconciledRecovery,
        journal_ns: JournalNs,
    ) -> Result<JournalRestartSummary> {
        ExecutionJournal::record_reconciled_recovery(path, proof, journal_ns)
    }

    pub fn truncate_torn_tail(path: &Path, torn: &TornJournalTail) -> Result<()> {
        ExecutionJournal::truncate_torn_tail(path, torn)
    }

    pub fn session_epoch(&self) -> u16 {
        self.inner.lock().session_epoch()
    }

    pub fn unresolved_count(&self) -> usize {
        self.inner.lock().unresolved_count()
    }

    pub fn is_unresolved(&self, client_id: &str) -> bool {
        self.inner.lock().is_unresolved(client_id)
    }

    pub fn next_arcus_client_order_id(&self) -> Result<ArcusClientOrderId> {
        self.inner.lock().next_arcus_client_order_id()
    }

    pub fn append_execution_record(&self, record: &ExecutionJournalRecord) -> Result<()> {
        self.inner.lock().append(record)
    }

    pub fn append(&self, event: &BasisJournalEvent) -> Result<()> {
        let mut guard = self.inner.lock();
        match event {
            BasisJournalEvent::SessionStart {
                network,
                arcus_symbol,
                hl_coin,
                dry_run,
                journal_ms,
            } => {
                let epoch = guard.session_epoch();
                guard.append(&ExecutionJournalRecord::SessionStart {
                    session_epoch: epoch,
                    venue: "arcus+hyperliquid".into(),
                    track: "arcus_xyz_basis".into(),
                    symbol: format!("{arcus_symbol}/{hl_coin}"),
                    journal_ns: JournalNs(journal_ms.saturating_mul(1_000_000)),
                    context: Some(TurnoverSessionContext {
                        network: network.clone(),
                        arcus_symbol: arcus_symbol.clone(),
                        lighter_rh_market_id: 0,
                        dry_run: *dry_run,
                        live_enabled: !dry_run,
                    }),
                })
            }
            BasisJournalEvent::IntentOpen {
                intent_id,
                kind,
                arcus_client_id,
                hl_cloid,
                qty,
                journal_ms,
            } => {
                let venue = match (arcus_client_id, hl_cloid) {
                    (Some(_), Some(_)) => "arcus+hyperliquid",
                    (Some(_), None) => "arcus",
                    (None, Some(_)) => "hyperliquid",
                    (None, None) => "basis",
                };
                guard.append(&ExecutionJournalRecord::IntentPendingCreate {
                    client_id: intent_id.clone(),
                    venue: venue.into(),
                    market_id: 0,
                    side: kind.clone(),
                    qty: qty.to_string(),
                    price: "0".into(),
                    journal_ns: JournalNs(journal_ms.saturating_mul(1_000_000)),
                    kind: Some(kind.clone()),
                })
            }
            BasisJournalEvent::IntentNotSent {
                intent_id,
                journal_ms,
            } => guard.append(&ExecutionJournalRecord::IntentCancelledLocally {
                client_id: intent_id.clone(),
                reason: "not_sent".into(),
                journal_ns: JournalNs(journal_ms.saturating_mul(1_000_000)),
            }),
            BasisJournalEvent::IntentTerminal {
                intent_id,
                status,
                inv_arc,
                inv_xyz,
                journal_ms,
                arcus_filled_qty,
                hl_filled_qty,
                ..
            } => {
                let filled_qty = arcus_filled_qty.or(*hl_filled_qty).unwrap_or(Decimal::ZERO);
                guard.append(&ExecutionJournalRecord::IntentTerminal {
                    client_id: intent_id.clone(),
                    order_id: None,
                    status: status.clone(),
                    filled_qty: filled_qty.to_string(),
                    avg_price: None,
                    journal_ns: JournalNs(journal_ms.saturating_mul(1_000_000)),
                    positions: Some(TurnoverPositionAudit {
                        arc_pos: Some(inv_arc.to_string()),
                        rh_pos: Some(inv_xyz.to_string()),
                        open_orders_arcus: None,
                        open_orders_rh: None,
                    }),
                })
            }
            BasisJournalEvent::CleanShutdown { journal_ms } => {
                guard.write_clean_shutdown(JournalNs(journal_ms.saturating_mul(1_000_000)))
            }
            BasisJournalEvent::ShutdownUnverified {
                reason,
                open_orders_arcus,
                open_orders_hl,
                inv_arc,
                inv_xyz,
                journal_ms,
                ..
            } => guard.write_shutdown_unverified_with_positions(
                reason.clone(),
                Some(TurnoverPositionAudit {
                    arc_pos: inv_arc.map(|d| d.to_string()),
                    rh_pos: inv_xyz.map(|d| d.to_string()),
                    open_orders_arcus: *open_orders_arcus,
                    open_orders_rh: *open_orders_hl,
                }),
                JournalNs(journal_ms.saturating_mul(1_000_000)),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::hyperliquid::{BestBidAsk, ValidatedBook};

    fn test_config() -> ArcusXyzBasisConfig {
        ArcusXyzBasisConfig {
            network: "mainnet".into(),
            arcus_symbol: "ANT-USD".into(),
            hl_dex: "xyz".into(),
            hl_coin: "xyz:ANT".into(),
            entry_bp: 10.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            persist_ms: 100,
            post_trade_refresh_lock: true,
            clip_usd: 500.0,
            max_notional_usd: 2_000.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 2.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 7_200_000,
            max_arcus_book_age_ms: 250,
            max_hl_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 2_000,
            slippage_bps: 8.0,
            allocated_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            canary_max_order_usd: 500.0,
            canary_max_total_notional_usd: 2_000.0,
            require_arcus_cancel_lease: false,
            require_hl_growth_mode: None,
            max_hl_deployer_fee_scale: 1.0,
            max_oracle_divergence_bps: 25.0,
            max_oracle_age_ms: 2_000,
            dry_run: true,
            // poll (100) <= adl halt_sla (200) and <= max_oracle_age (2000) keep the fixture
            // internally consistent with the new SLA/freshness-vs-poll validation guards.
            poll_interval_ms: 100,
            account_refresh_interval_ms: 1_000,
            order_budget: OrderBudgetConfig::default(),
            tail_risk: TailRiskConfig::default(),
            live_peg_sources_enabled: false,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            shm_book_feed: ShmBookFeedConfig::default(),
            arcus_entry_fee_bps: default_arcus_entry_fee_bps(),
            arcus_exit_fee_bps: default_arcus_exit_fee_bps(),
            hl_entry_fee_bps: default_hl_entry_fee_bps(),
            hl_exit_fee_bps: default_hl_exit_fee_bps(),
            fee_rebate_bps: 0.0,
            take_fraction: default_take_fraction(),
            residual_policy: default_residual_policy(),
            spread_cost_entry_coeff: 0.0,
            funding_settlement: FundingSettlementConfig::default(),
            latency_budget: LatencyBudgetConfig::default(),
            slow_band_enabled: false,
            slow_band: crate::strategy::slow_band::SlowBandConfig::default(),
            scan_gates_enabled: false,
            scan_gates: crate::strategy::scan_gates::ScanGateConfig::default(),
            oneleg_recovery: crate::strategy::oneleg::OneLegRecoveryConfig::default(),
            min_protective_close_margin_bps: 0.0,
            max_mtm_equity_drawdown_pct: default_max_mtm_drawdown_pct(),
            hard_cap_file_path: None,
            halt_state_path: None,
            equity_weight: default_equity_weight(),
            equity_buffer_arcus_usd: 0.0,
            equity_buffer_hl_usd: 0.0,
            leverage: default_leverage(),
            corporate_actions: CorporateActionMonitorConfig::default(),
            execution_mode: BasisExecutionMode::default(),
            shared_quota: BasisSharedQuotaConfig::default(),
            dms_preset: BasisDmsPreset::default(),
            dms_max_daily_fires: default_dms_max_daily_fires(),
            journal_path: PathBuf::from("state/test-journal.ndjson"),
            daily_loss_state_path: PathBuf::from("state/test-daily-loss.json"),
        }
    }

    fn zero_fee_test_config() -> ArcusXyzBasisConfig {
        let mut cfg = test_config();
        cfg.arcus_entry_fee_bps = 0.0;
        cfg.arcus_exit_fee_bps = 0.0;
        cfg.hl_entry_fee_bps = 0.0;
        cfg.hl_exit_fee_bps = 0.0;
        cfg
    }

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn arc_book(ts: u64, bid: &str, ask: &str, sz: &str) -> ArcusBookSnapshot {
        ArcusBookSnapshot {
            source_ms: ts,
            receipt_ms: ts,
            bid_px: d(bid),
            bid_sz: d(sz),
            ask_px: d(ask),
            ask_sz: d(sz),
        }
    }

    fn xyz_book(ts: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> ValidatedBook {
        ValidatedBook {
            bbo: BestBidAsk {
                coin: "xyz:ANT".into(),
                timestamp_ms: ts,
                bid: d(bids[0].0),
                bid_size: d(bids[0].1),
                ask: d(asks[0].0),
                ask_size: d(asks[0].1),
            },
            bids: bids.iter().map(|(p, s)| (d(p), d(s))).collect(),
            asks: asks.iter().map(|(p, s)| (d(p), d(s))).collect(),
        }
    }

    #[test]
    fn cap_every_leg_and_allow_small_reduce_only_exit() {
        let mut cfg = test_config();
        cfg.persist_ms = 0;
        cfg.clip_usd = 50.0;
        cfg.canary_max_order_usd = 50.0;
        cfg.max_notional_usd = 100.0;
        cfg.residual_policy = ResidualRecoveryPolicy::PreferHedgeVenue;
        let g = DailyLossGuard::open(None, 0.05, 500.0, 1).unwrap();
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        let now = cfg.max_hold_ms + 10;
        let a = arc_book(now, "99.99", "100.01", "10");
        let x = xyz_book(now, &[("100.20", "10")], &[("100.22", "10")]);
        let enter = engine.on_books(now, &a, &x, now, &g, true);
        let BasisAction::EnterPairIoc {
            qty,
            arcus_limit_px,
            xyz_limit_px,
            ..
        } = enter
        else {
            panic!("expected entry");
        };
        assert!(qty * arcus_limit_px <= d("50") && qty * xyz_limit_px.max(x.bbo.bid) <= d("50"));
        for pos in ["1", "0.03"] {
            let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
            engine.reconcile_positions(d(pos), -d(pos), 1, 1, 1);
            let BasisAction::ExitPairIoc {
                qty,
                arcus_limit_px,
                xyz_limit_px,
                ..
            } = engine.on_books(now, &a, &x, now, &g, true)
            else {
                panic!("expected timed exit for {pos}");
            };
            assert!(qty * xyz_limit_px <= d("50") && qty * arcus_limit_px.max(a.bid_px) <= d("50"));
            if pos == "0.03" {
                assert_eq!(qty, d(pos));
            }
        }
        engine.reconcile_positions(d("1"), Decimal::ZERO, now - 50, now - 50, now - 50);
        let BasisAction::HedgeResidualXyz {
            qty, limit_price, ..
        } = engine.on_books(now, &a, &x, now, &g, true)
        else {
            panic!("expected residual");
        };
        assert!(qty * limit_price.max(x.bbo.bid) <= d("50"));
    }

    #[test]
    fn live_raw_edge_cap_matches_oos_boundaries() {
        let g = DailyLossGuard::open(None, 0.05, 500.0, 1).unwrap();
        for (bid, ask, admitted) in [
            ("100.34", "100.35", true),
            ("100.36", "100.37", false),
            ("100.48", "100.49", false),
        ] {
            let mut cfg = test_config();
            cfg.persist_ms = 0;
            let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
            let action = engine.on_books(
                1000,
                &arc_book(1000, "99.99", "100", "10"),
                &xyz_book(1000, &[(bid, "10")], &[(ask, "10")]),
                1000,
                &g,
                true,
            );
            assert_eq!(matches!(action, BasisAction::EnterPairIoc { .. }), admitted);
        }
    }

    #[test]
    fn config_and_canary_caps_enforce_safety_bounds() {
        let mut cfg = test_config();
        assert!(cfg.validate().is_ok());
        // Cannot launch live canary while dry_run=true.
        assert!(cfg.validate_canary_caps().is_err());

        cfg.dry_run = false;
        assert!(cfg.validate_canary_caps().is_ok());

        cfg.clip_usd = 550.0;
        assert!(cfg.validate_canary_caps().is_err());

        cfg.clip_usd = 100.0;
        cfg.hl_coin = "ANT".into(); // missing xyz: prefix when hl_dex="xyz"
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn config_rejects_out_of_bounds_account_refresh_interval() {
        let mut cfg = test_config();
        assert!(cfg.validate().is_ok());

        cfg.account_refresh_interval_ms = cfg.poll_interval_ms - 1;
        assert!(cfg.validate().is_err());

        cfg.account_refresh_interval_ms = cfg.max_hl_book_age_ms + 1;
        assert!(cfg.validate().is_err());

        cfg.account_refresh_interval_ms = cfg.poll_interval_ms;
        assert!(cfg.validate().is_ok());

        cfg.account_refresh_interval_ms = cfg.max_hl_book_age_ms;
        assert!(cfg.validate().is_ok());

        let without_refresh = include_str!("../../config.arcus_xyz_basis.example.toml")
            .replace("account_refresh_interval_ms = 1000\n", "");
        let parsed: ArcusXyzBasisConfig = toml::from_str(&without_refresh).unwrap();
        assert_eq!(parsed.account_refresh_interval_ms, 1_000);
        assert!(parsed.validate().is_ok());
    }

    #[test]
    fn causal_persistence_blocks_spike_and_admits_sustained_edge() {
        let mut engine = ArcusXyzBasisEngine::new(zero_fee_test_config()).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();

        // +12.99 bp edge (buy Arcus @ 99.92, sell xyz @ 100.05) -> first tick only arms persistence!
        let a1 = arc_book(1_000, "99.90", "99.92", "50");
        let x1 = xyz_book(1_000, &[("100.05", "50")], &[("100.07", "50")]);
        assert_eq!(
            engine.on_books(1_000, &a1, &x1, 1_000, &guard, true),
            BasisAction::Hold {
                reason: "persistence_arming"
            }
        );

        // Spike collapses at +60ms (< 100ms): must reset persistence and never fire!
        let a2 = arc_book(1_060, "100.03", "100.05", "50");
        assert_eq!(
            engine.on_books(1_060, &a2, &x1, 1_000, &guard, true),
            BasisAction::Hold {
                reason: "below_entry_threshold"
            }
        );
        assert_eq!(engine.counters.persist_reset_count, 1);

        // Sustained dislocation >= 100ms fires EnterPairIoc.
        let a3 = arc_book(2_000, "99.90", "99.92", "50");
        assert!(matches!(
            engine.on_books(2_000, &a3, &x1, 2_000, &guard, true),
            BasisAction::Hold {
                reason: "persistence_arming"
            }
        ));
        let a4 = arc_book(2_110, "99.90", "99.92", "50");
        let act = engine.on_books(2_110, &a4, &x1, 2_000, &guard, true);
        match act {
            BasisAction::EnterPairIoc {
                direction_arcus_buy,
                qty,
                brake_scale,
                ..
            } => {
                assert!(direction_arcus_buy);
                assert!(qty > d("4.9") && qty < d("5.1"));
                assert_eq!(brake_scale, 1.0);
            }
            other => panic!("expected EnterPairIoc, got {other:?}"),
        }
        assert!(engine.in_flight());
    }

    #[test]
    fn leung_li_cap_and_asymmetric_ladder_and_progressive_brake_work_together() {
        let mut cfg = zero_fee_test_config();
        cfg.persist_ms = 0;
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        let mut guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();

        // 50 bp dislocation exceeds max_entry_bp=35 -> blocked by Leung-Li!
        let a_brk = arc_book(1_000, "99.48", "99.50", "50");
        let x_brk = xyz_book(1_000, &[("100.00", "50")], &[("100.02", "50")]);
        assert_eq!(
            engine.on_books(1_000, &a_brk, &x_brk, 1_000, &guard, true),
            BasisAction::Hold {
                reason: "leung_li_structural_cap"
            }
        );
        assert_eq!(engine.counters.leung_li_blocked, 1);

        // Engage Tier 2 soft brake (r_dd = 0.50 -> $25 loss on $50 budget -> risk_scale = 0.50x).
        guard.check(975.0, 100).unwrap();
        assert_eq!(guard.risk_scale(), 0.50);

        // Also seed 10 ANT (~$1000 = 50% of $2000 max_notional) -> ladder penalty > 0 raises req > 10 bp.
        engine.reconcile_positions(d("10"), d("-10"), 1_000, 1_000, 1_000);
        // +10.2 bp edge is enough for flat 10.0 bp, NOT enough for ladder req (10 + 2/3 ~= 10.67 bp)!
        let a_low = arc_book(1_200, "99.90", "99.92", "50");
        let x_low = xyz_book(1_200, &[("100.022", "50")], &[("100.042", "50")]);
        assert_eq!(
            engine.on_books(1_200, &a_low, &x_low, 1_200, &guard, true),
            BasisAction::Hold {
                reason: "below_entry_threshold"
            }
        );

        // +13 bp clears ladder hurdle and scales clip $500 * 0.50 = $250 (~2.502 ANT).
        let x_ok = xyz_book(1_300, &[("100.05", "50")], &[("100.07", "50")]);
        match engine.on_books(1_300, &a_low, &x_ok, 1_200, &guard, true) {
            BasisAction::EnterPairIoc {
                qty, brake_scale, ..
            } => {
                assert_eq!(brake_scale, 0.50);
                assert!(qty > d("2.4") && qty < d("2.6"));
            }
            other => panic!("expected scaled add entry, got {other:?}"),
        }
    }

    #[test]
    fn unhedged_residual_prioritizes_visible_depth_xyz_hedge() {
        let mut cfg = test_config();
        cfg.persist_ms = 0;
        cfg.take_fraction = 0.5;
        cfg.residual_policy = ResidualRecoveryPolicy::PreferHedgeVenue;
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();
        // Long 5 Arcus, short only 2 xyz -> unhedged +3 needs sell 3 on xyz, but only 1.8 within limit!
        engine.reconcile_positions(d("5"), d("-2"), 1_450, 1_450, 1_450);
        let a = arc_book(1_500, "99.90", "99.92", "50");
        let x = xyz_book(
            1_500,
            &[("100.05", "1.0"), ("99.98", "0.8"), ("99.00", "20.0")],
            &[("100.07", "50")],
        );
        match engine.on_books(1_500, &a, &x, 1_500, &guard, true) {
            BasisAction::HedgeResidualXyz {
                is_buy,
                qty,
                reduce_only,
                ..
            } => {
                assert!(!is_buy);
                assert_eq!(qty, d("1.8"));
                assert!(!reduce_only); // deepening short xyz from -2 to -3.8
            }
            other => panic!("expected HedgeResidualXyz, got {other:?}"),
        }
    }

    #[test]
    fn journal_enforces_restart_barrier_until_terminal_reconciliation() {
        let path = std::env::temp_dir()
            .join(format!("aleph-basis-journal-{}", uuid::Uuid::new_v4()))
            .join("basis.ndjson");
        let journal = BasisJournal::open_and_check_restart(path.clone()).unwrap();
        assert_eq!(journal.session_epoch(), 1);
        assert!(BasisJournal::open_and_check_restart(path.clone()).is_err());

        let start = |journal_ms| BasisJournalEvent::SessionStart {
            network: "mainnet".into(),
            arcus_symbol: "ANT-USD".into(),
            hl_coin: "xyz:ANT".into(),
            dry_run: true,
            journal_ms,
        };
        journal.append(&start(900)).unwrap();
        // Unpaired SessionStart blocks restart even before any intent is opened.
        assert!(BasisJournal::check_clean_restart(&path).is_err());

        journal
            .append(&BasisJournalEvent::IntentOpen {
                intent_id: "i-1".into(),
                kind: "entry".into(),
                arcus_client_id: Some("arc-1".into()),
                hl_cloid: Some("0x01".into()),
                qty: d("0.5"),
                journal_ms: 1_000,
            })
            .unwrap();
        assert_eq!(journal.unresolved_count(), 1);

        // Unresolved intent blocks restart!
        assert!(BasisJournal::check_clean_restart(&path).is_err());

        journal
            .append(&BasisJournalEvent::IntentTerminal {
                intent_id: "i-1".into(),
                status: "reconciled".into(),
                inv_arc: d("0.5"),
                inv_xyz: d("-0.5"),
                journal_ms: 1_200,
                arcus_status: None,
                arcus_filled_qty: None,
                hl_status: None,
                hl_filled_qty: None,
                hl_terminal_at_ms: None,
                hl_account_time_ms: None,
            })
            .unwrap();
        assert_eq!(journal.unresolved_count(), 0);
        // Unpaired SessionStart still blocks restart until CleanShutdown!
        assert!(BasisJournal::check_clean_restart(&path).is_err());

        journal
            .append(&BasisJournalEvent::CleanShutdown { journal_ms: 1_250 })
            .unwrap();
        assert!(BasisJournal::check_clean_restart(&path).is_ok());
        drop(journal);

        // Next session allocates strictly monotonic epoch 2.
        let journal2 = BasisJournal::open_and_check_restart(path.clone()).unwrap();
        assert_eq!(journal2.session_epoch(), 2);
        journal2.append(&start(1_280)).unwrap();

        // Any ShutdownUnverified (including residual_position) blocks restart until RecoveryReconciled.
        journal2
            .append(&BasisJournalEvent::ShutdownUnverified {
                reason: "cancel_unknown".into(),
                cancel_ok: false,
                open_orders_arcus: Some(0),
                open_orders_hl: Some(0),
                inv_arc: Some(Decimal::ZERO),
                inv_xyz: Some(Decimal::ZERO),
                journal_ms: 1_300,
            })
            .unwrap();
        assert!(BasisJournal::check_clean_restart(&path).is_err());

        journal2
            .append(&BasisJournalEvent::ShutdownUnverified {
                reason: "open_orders_remaining".into(),
                cancel_ok: true,
                open_orders_arcus: Some(1),
                open_orders_hl: Some(0),
                inv_arc: Some(Decimal::ZERO),
                inv_xyz: Some(Decimal::ZERO),
                journal_ms: 1_350,
            })
            .unwrap();
        assert!(BasisJournal::check_clean_restart(&path).is_err());

        journal2
            .append(&BasisJournalEvent::ShutdownUnverified {
                reason: "residual_position".into(),
                cancel_ok: true,
                open_orders_arcus: Some(0),
                open_orders_hl: Some(0),
                inv_arc: Some(d("0.5")),
                inv_xyz: Some(d("-0.5")),
                journal_ms: 1_400,
            })
            .unwrap();
        assert!(BasisJournal::check_clean_restart(&path).is_err());
        drop(journal2);

        BasisJournal::record_reconciled_recovery(
            &path,
            &ReconciledRecovery {
                recovered_epoch: 2,
                resolved_client_ids: vec![],
                venues: vec!["arcus".into(), "hyperliquid".into()],
                evidence: "verified flat and empty open orders".into(),
            },
            JournalNs(1_420_000_000),
        )
        .unwrap();
        assert!(BasisJournal::check_clean_restart(&path).is_ok());

        // ShutdownUnverified must never clear an unresolved IntentOpen.
        let journal3 = BasisJournal::open_and_check_restart(path.clone()).unwrap();
        assert_eq!(journal3.session_epoch(), 3);
        journal3.append(&start(1_450)).unwrap();
        journal3
            .append(&BasisJournalEvent::IntentOpen {
                intent_id: "i-2".into(),
                kind: "entry".into(),
                arcus_client_id: Some("arc-2".into()),
                hl_cloid: Some("0x02".into()),
                qty: d("0.5"),
                journal_ms: 1_500,
            })
            .unwrap();
        journal3
            .append(&BasisJournalEvent::ShutdownUnverified {
                reason: "residual_position".into(),
                cancel_ok: true,
                open_orders_arcus: Some(0),
                open_orders_hl: Some(0),
                inv_arc: Some(d("0.5")),
                inv_xyz: Some(Decimal::ZERO),
                journal_ms: 1_550,
            })
            .unwrap();
        let err = BasisJournal::check_clean_restart(&path).unwrap_err();
        assert!(err.to_string().contains("unresolved intents"));

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    fn hl_state(coin: &str, szi: &str, time: u64) -> HlAccountState {
        use crate::exchanges::hyperliquid::{AssetPosition, MarginSummary, Position as HlPos};
        HlAccountState {
            margin_summary: MarginSummary {
                account_value: "1000".into(),
                total_ntl_pos: "0".into(),
                total_margin_used: "0".into(),
            },
            asset_positions: if coin.is_empty() {
                vec![]
            } else {
                vec![AssetPosition {
                    position: HlPos {
                        coin: coin.into(),
                        szi: szi.into(),
                        entry_px: Some("100".into()),
                        unrealized_pnl: "0".into(),
                        liquidation_px: None,
                    },
                }]
            },
            withdrawable: "1000".into(),
            time,
        }
    }

    fn hl_located(
        cloid: &str,
        is_buy: bool,
        orig_sz: &str,
        rem_sz: &str,
        limit_px: &str,
        status: &str,
        status_ts: u64,
    ) -> crate::exchanges::hyperliquid::LocatedOrder {
        use crate::exchanges::hyperliquid::LocatedOrder;
        LocatedOrder {
            order: HlOpenOrder {
                coin: "xyz:ANT".into(),
                side: if is_buy { "B".into() } else { "A".into() },
                limit_px: limit_px.into(),
                sz: rem_sz.into(),
                oid: 77,
                timestamp: status_ts,
                cloid: Some(cloid.into()),
                original_size: Some(orig_sz.into()),
            },
            status: status.into(),
            status_timestamp: status_ts,
        }
    }

    #[test]
    fn parse_hl_market_position_fails_closed_on_malformed_duplicate_or_zero_time() {
        assert_eq!(
            parse_hl_market_position(&hl_state("xyz:ANT", "-1.25", 10_000), "xyz:ANT").unwrap(),
            d("-1.25")
        );
        assert_eq!(
            parse_hl_market_position(&hl_state("xyz:OTHER", "2", 10_000), "xyz:ANT").unwrap(),
            Decimal::ZERO
        );
        assert!(
            parse_hl_market_position(&hl_state("xyz:ANT", "bad_num", 10_000), "xyz:ANT").is_err()
        );
        assert!(parse_hl_market_position(&hl_state("xyz:ANT", "1.0", 0), "xyz:ANT").is_err());

        let mut dup = hl_state("xyz:ANT", "1.0", 10_000);
        dup.asset_positions.push(dup.asset_positions[0].clone());
        assert!(parse_hl_market_position(&dup, "xyz:ANT").is_err());
    }

    #[test]
    fn classify_hl_submit_rejects_resting_and_distinguishes_terminal_vs_ambiguous() {
        assert_eq!(
            classify_hl_submit(
                &Ok(vec![HlExecutionStatus::Resting { order_id: 9 }]),
                d("1")
            ),
            HlSubmitOutcome::UnexpectedResting { order_id: 9 }
        );
        assert_eq!(
            classify_hl_submit(
                &Ok(vec![HlExecutionStatus::Filled {
                    order_id: 10,
                    total_size: d("0.5"),
                    average_price: d("100.1"),
                }]),
                d("1")
            ),
            HlSubmitOutcome::FilledAck {
                order_id: 10,
                total_size: d("0.5"),
                average_price: d("100.1"),
            }
        );
        assert_eq!(
            classify_hl_submit(&Ok(vec![HlExecutionStatus::Canceled]), d("1")),
            HlSubmitOutcome::CanceledAck
        );
        assert_eq!(
            classify_hl_submit(
                &Ok(vec![HlExecutionStatus::Rejected {
                    reason: "min ntl".into()
                }]),
                d("1")
            ),
            HlSubmitOutcome::DefinitiveRejected {
                reason: "min ntl".into()
            }
        );
        assert_eq!(
            classify_hl_submit(
                &Err(anyhow::Error::new(HlSubmissionError::Rejected(
                    "bad".into()
                ))),
                d("1")
            ),
            HlSubmitOutcome::DefinitiveRejected {
                reason: "bad".into()
            }
        );
        assert!(matches!(
            classify_hl_submit(
                &Err(anyhow::Error::new(HlSubmissionError::Uncertain(
                    "timeout".into()
                ))),
                d("1")
            ),
            HlSubmitOutcome::Ambiguous { .. }
        ));
        assert!(matches!(
            classify_hl_submit(&Ok(vec![]), d("1")),
            HlSubmitOutcome::Ambiguous { .. }
        ));
    }

    #[test]
    fn verify_hl_leg_terminal_enforces_cloid_and_watermark() {
        let intent = HlLegIntent {
            cloid: "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            coin: "xyz:ANT".into(),
            is_buy: false,
            qty: d("1.0"),
            limit_price: d("99.5"),
            sent_at_ms: 5_000,
            prev_inv_xyz: Decimal::ZERO,
        };
        let filled_submit = HlSubmitOutcome::FilledAck {
            order_id: 77,
            total_size: d("1.0"),
            average_price: d("100.0"),
        };
        let ambig = HlSubmitOutcome::Ambiguous {
            reason: "http timeout".into(),
        };
        let loc_filled = hl_located(&intent.cloid, false, "1.0", "0.0", "99.5", "filled", 5_100);

        // Resting is always fatal.
        assert!(
            verify_hl_leg_terminal(
                &intent,
                &HlSubmitOutcome::UnexpectedResting { order_id: 1 },
                &HlOrderLookup::Unknown,
                &[],
                Decimal::ZERO,
                5_200,
            )
            .is_err()
        );
        // Open lookup is fatal.
        assert!(
            verify_hl_leg_terminal(
                &intent,
                &ambig,
                &HlOrderLookup::Found(hl_located(
                    &intent.cloid,
                    false,
                    "1.0",
                    "1.0",
                    "99.5",
                    "open",
                    5_100,
                )),
                &[],
                Decimal::ZERO,
                5_200,
            )
            .is_err()
        );
        // Ambiguous + Unknown stays pending (Ok(None)), never terminal!
        assert_eq!(
            verify_hl_leg_terminal(
                &intent,
                &ambig,
                &HlOrderLookup::Unknown,
                &[],
                Decimal::ZERO,
                5_500,
            )
            .unwrap(),
            None
        );
        // Stale account watermark < terminal_at_ms -> Ok(None) (retry).
        assert_eq!(
            verify_hl_leg_terminal(
                &intent,
                &filled_submit,
                &HlOrderLookup::Found(loc_filled.clone()),
                &[],
                d("-1.0"),
                5_050,
            )
            .unwrap(),
            None
        );
        // Fresh watermark + exact delta -> Ok(Some(VerifiedLegTerminal)).
        let ok = verify_hl_leg_terminal(
            &intent,
            &filled_submit,
            &HlOrderLookup::Found(loc_filled.clone()),
            &[],
            d("-1.0"),
            5_100,
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok.filled_qty, d("1.0"));
        assert_eq!(ok.avg_price, Some(d("100.0")));

        let wrong_order_ack = HlSubmitOutcome::FilledAck {
            order_id: 78,
            total_size: d("1.0"),
            average_price: d("100.0"),
        };
        assert!(
            verify_hl_leg_terminal(
                &intent,
                &wrong_order_ack,
                &HlOrderLookup::Found(loc_filled),
                &[],
                d("-1.0"),
                5_100,
            )
            .is_err()
        );

        // Definitive reject with Unknown lookup + unchanged inv_xyz -> Ok(Some(rejected, 0)).
        let rej = verify_hl_leg_terminal(
            &intent,
            &HlSubmitOutcome::DefinitiveRejected {
                reason: "rejected".into(),
            },
            &HlOrderLookup::Unknown,
            &[],
            Decimal::ZERO,
            5_200,
        )
        .unwrap()
        .unwrap();
        assert_eq!(rej.status, "rejected");
        assert_eq!(rej.filled_qty, Decimal::ZERO);

        // Hyperliquid FilledAck average_price must be positive and within the journaled IOC limit.
        let sell_bad_px = HlSubmitOutcome::FilledAck {
            order_id: 77,
            total_size: d("1.0"),
            average_price: d("99.49"),
        };
        let loc_sell = hl_located(&intent.cloid, false, "1.0", "0.0", "99.5", "filled", 5_100);
        assert!(
            verify_hl_leg_terminal(
                &intent,
                &sell_bad_px,
                &HlOrderLookup::Found(loc_sell.clone()),
                &[],
                d("-1.0"),
                5_100,
            )
            .is_err()
        );
        let sell_zero_px = HlSubmitOutcome::FilledAck {
            order_id: 77,
            total_size: d("1.0"),
            average_price: Decimal::ZERO,
        };
        assert!(
            verify_hl_leg_terminal(
                &intent,
                &sell_zero_px,
                &HlOrderLookup::Found(loc_sell.clone()),
                &[],
                d("-1.0"),
                5_100,
            )
            .is_err()
        );
        let sell_exact_px = HlSubmitOutcome::FilledAck {
            order_id: 77,
            total_size: d("1.0"),
            average_price: intent.limit_price,
        };
        assert!(
            verify_hl_leg_terminal(
                &intent,
                &sell_exact_px,
                &HlOrderLookup::Found(loc_sell),
                &[],
                d("-1.0"),
                5_100,
            )
            .unwrap()
            .is_some()
        );

        let buy_intent = HlLegIntent {
            is_buy: true,
            ..intent.clone()
        };
        let loc_buy = hl_located(
            &buy_intent.cloid,
            true,
            "1.0",
            "0.0",
            "99.5",
            "filled",
            5_100,
        );
        let buy_bad_px = HlSubmitOutcome::FilledAck {
            order_id: 77,
            total_size: d("1.0"),
            average_price: d("99.51"),
        };
        assert!(
            verify_hl_leg_terminal(
                &buy_intent,
                &buy_bad_px,
                &HlOrderLookup::Found(loc_buy.clone()),
                &[],
                d("1.0"),
                5_100,
            )
            .is_err()
        );
        let buy_exact_px = HlSubmitOutcome::FilledAck {
            order_id: 77,
            total_size: d("1.0"),
            average_price: buy_intent.limit_price,
        };
        assert!(
            verify_hl_leg_terminal(
                &buy_intent,
                &buy_exact_px,
                &HlOrderLookup::Found(loc_buy.clone()),
                &[],
                d("1.0"),
                5_100,
            )
            .unwrap()
            .is_some()
        );
        let open_by_oid_no_cloid = HlOpenOrder {
            coin: "xyz:ANT".into(),
            side: "B".into(),
            limit_px: "99.5".into(),
            sz: "1.0".into(),
            oid: 77,
            timestamp: 5_100,
            cloid: None,
            original_size: Some("1.0".into()),
        };
        assert!(
            verify_hl_leg_terminal(
                &buy_intent,
                &ambig,
                &HlOrderLookup::Found(loc_buy.clone()),
                std::slice::from_ref(&open_by_oid_no_cloid),
                d("1.0"),
                5_100,
            )
            .is_err()
        );
        assert!(
            verify_hl_leg_terminal(
                &buy_intent,
                &buy_exact_px,
                &HlOrderLookup::Found(loc_buy),
                &[open_by_oid_no_cloid],
                d("1.0"),
                5_100,
            )
            .is_err()
        );
    }

    #[test]
    fn verify_arcus_leg_terminal_never_trusts_http_202_alone_and_checks_fills_and_position() {
        let mut intent = ArcusLegIntent {
            market_id: 7,
            client_id: "axb123".into(),
            side: ArcusSide::Buy,
            qty: d("1.0"),
            limit_price: d("100.0"),
            sent_at_us: 10_000_000,
            prev_inv_arc: Decimal::ZERO,
        };
        let receipt_202 = ArcusOrderReceipt {
            http_status: 202,
            status: "accepted".into(),
            order_id: Some("arc-ord-1".into()),
            client_id: Some("axb123".into()),
            rejection_reason: None,
        };
        let accepted = classify_arcus_submit(&Ok(receipt_202), "axb123");
        assert!(matches!(
            accepted,
            ArcusSubmitOutcome::GatewayAccepted { .. }
        ));

        // HTTP 202 + missing history stays pending (Ok(None)).
        assert_eq!(
            verify_arcus_leg_terminal(&intent, &accepted, None, &[], &[], &[], Decimal::ZERO)
                .unwrap(),
            None
        );

        let mut arc_order = ArcusOrder {
            order_id: "arc-ord-1".into(),
            client_id: Some("axb123".into()),
            market_id: 7,
            side: ArcusSide::Buy,
            status: "FILLED".into(),
            price: d("100.0"),
            cancel_reason: None,
            original_size: d("1.0"),
            remaining_size: Decimal::ZERO,
            created_at: Some(10_000_100),
            updated_at: 10_050_000,
        };
        let mut arc_fill = ArcusFill {
            trade_id: "tr-1".into(),
            order_id: "arc-ord-1".into(),
            client_id: Some("axb123".into()),
            market_id: 7,
            side: ArcusSide::Buy,
            size: d("1.0"),
            price: d("99.95"),
            fee: d("0.01"),
            role: "TAKER".into(),
            created_at: 10_050_000,
        };

        // Still in open_orders -> Ok(None).
        assert_eq!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                std::slice::from_ref(&arc_order),
                &[],
                std::slice::from_ref(&arc_fill),
                d("1.0"),
            )
            .unwrap(),
            None
        );
        // Terminal order without matching fills -> Ok(None).
        assert_eq!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                &[],
                d("1.0")
            )
            .unwrap(),
            None
        );
        // Terminal order + matching fill + stale inventory -> Ok(None).
        assert_eq!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                std::slice::from_ref(&arc_fill),
                Decimal::ZERO,
            )
            .unwrap(),
            None
        );
        // Terminal order + matching fills + matching inventory -> Ok(Some(...)).
        let ok = verify_arcus_leg_terminal(
            &intent,
            &accepted,
            Some(&arc_order),
            &[],
            &[],
            std::slice::from_ref(&arc_fill),
            d("1.0"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok.status, "filled");
        assert_eq!(ok.filled_qty, d("1.0"));
        assert_eq!(ok.avg_price, Some(d("99.95")));

        let ambiguous = ArcusSubmitOutcome::Ambiguous {
            reason: "http timeout".into(),
        };
        let history = std::slice::from_ref(&arc_order);
        let fills = std::slice::from_ref(&arc_fill);
        assert!(
            verify_arcus_leg_terminal(&intent, &ambiguous, None, &[], history, fills, d("1.0"))
                .unwrap()
                .is_some()
        );
        let open_without_client_id = ArcusOrder {
            order_id: arc_order.order_id.clone(),
            client_id: None,
            market_id: arc_order.market_id,
            side: arc_order.side,
            status: "OPEN".into(),
            price: arc_order.price,
            cancel_reason: None,
            original_size: arc_order.original_size,
            remaining_size: arc_order.original_size,
            created_at: arc_order.created_at,
            updated_at: arc_order.updated_at,
        };
        assert_eq!(
            verify_arcus_leg_terminal(
                &intent,
                &ambiguous,
                None,
                &[open_without_client_id],
                history,
                fills,
                d("1.0"),
            )
            .unwrap(),
            None
        );

        let client_id = arc_fill.client_id.replace("different-client-id".into());
        assert!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                std::slice::from_ref(&arc_fill),
                d("1.0"),
            )
            .is_err()
        );
        arc_fill.client_id = client_id;

        // Hard rejection with empty order_history/fills and unchanged position -> Ok(Some(rejected)).
        let hard_rej = classify_arcus_submit(
            &Err(anyhow::Error::new(ArcusExecutionError::Rejected {
                path: "/v1/order",
                status: reqwest::StatusCode::BAD_REQUEST,
                message: "min_notional".into(),
            })),
            "axb123",
        );
        let rej = verify_arcus_leg_terminal(&intent, &hard_rej, None, &[], &[], &[], Decimal::ZERO)
            .unwrap()
            .unwrap();
        assert_eq!(rej.status, "rejected");
        assert_eq!(rej.filled_qty, Decimal::ZERO);

        // An impossible fill beyond the signed price cannot clear the intent,
        // even when its quantity agrees with the order and account position.
        arc_fill.price = d("100.01");
        assert!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                std::slice::from_ref(&arc_fill),
                d("1.0"),
            )
            .is_err()
        );
        intent.side = ArcusSide::Sell;
        arc_order.side = ArcusSide::Sell;
        arc_fill.side = ArcusSide::Sell;
        let verify_sale = |fill: &ArcusFill| {
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                std::slice::from_ref(fill),
                d("-1.0"),
            )
        };
        arc_fill.price = d("99.99");
        assert!(verify_sale(&arc_fill).is_err());
        arc_fill.price = intent.limit_price;
        assert!(verify_sale(&arc_fill).unwrap().is_some());

        // Identical duplicate trade_id is idempotently deduped, while conflicting duplicate size/price fails closed.
        let mk_fill = |size: Decimal, price: Decimal| ArcusFill {
            trade_id: "tr-1".into(),
            order_id: "arc-ord-1".into(),
            client_id: Some("axb123".into()),
            market_id: 7,
            side: ArcusSide::Sell,
            size,
            price,
            fee: d("0.01"),
            role: "TAKER".into(),
            created_at: 10_050_000,
        };
        let dup_identical = [
            mk_fill(d("1.0"), intent.limit_price),
            mk_fill(d("1.0"), intent.limit_price),
        ];
        assert!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                &dup_identical,
                d("-1.0"),
            )
            .unwrap()
            .is_some()
        );
        let conflicting_px = [
            mk_fill(d("1.0"), intent.limit_price),
            mk_fill(d("1.0"), d("100.05")),
        ];
        assert!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                &conflicting_px,
                d("-1.0"),
            )
            .is_err()
        );
        let conflicting_sz = [
            mk_fill(d("1.0"), intent.limit_price),
            mk_fill(d("0.5"), intent.limit_price),
        ];
        assert!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                &conflicting_sz,
                d("-1.0"),
            )
            .is_err()
        );

        let valid_sell_fill = mk_fill(d("1.0"), intent.limit_price);
        let mut wrong_mkt_direct = ArcusOrder {
            order_id: arc_order.order_id.clone(),
            client_id: arc_order.client_id.clone(),
            market_id: 99,
            side: arc_order.side,
            status: arc_order.status.clone(),
            price: arc_order.price,
            cancel_reason: None,
            original_size: arc_order.original_size,
            remaining_size: arc_order.remaining_size,
            created_at: arc_order.created_at,
            updated_at: arc_order.updated_at,
        };
        let gw_rej = ArcusSubmitOutcome::GatewayRejected {
            order_id: Some("arc-ord-1".into()),
            reason: "rejected".into(),
        };
        assert!(
            verify_arcus_leg_terminal(
                &intent,
                &gw_rej,
                Some(&wrong_mkt_direct),
                &[],
                &[],
                &[],
                Decimal::ZERO,
            )
            .is_err()
        );
        wrong_mkt_direct.market_id = 7;

        let hist_open = ArcusOrder {
            status: "OPEN".into(),
            remaining_size: d("1.0"),
            ..wrong_mkt_direct
        };
        assert_eq!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[hist_open],
                std::slice::from_ref(&valid_sell_fill),
                d("-1.0"),
            )
            .unwrap(),
            None
        );

        let canceled = || ArcusOrder {
            order_id: arc_order.order_id.clone(),
            client_id: arc_order.client_id.clone(),
            market_id: 7,
            side: arc_order.side,
            status: "CANCELED".into(),
            price: arc_order.price,
            cancel_reason: None,
            original_size: arc_order.original_size,
            remaining_size: d("1.0"),
            created_at: arc_order.created_at,
            updated_at: arc_order.updated_at,
        };
        let check_cancel = |direct: Option<&ArcusOrder>, history: &[ArcusOrder]| {
            verify_arcus_leg_terminal(
                &intent,
                &ambiguous,
                direct,
                &[],
                history,
                &[],
                Decimal::ZERO,
            )
        };
        assert!(
            check_cancel(Some(&canceled()), &[canceled()])
                .unwrap()
                .is_some()
        );
        for reason in ["MODIFY_CANCELED", "UNKNOWN_CANCEL"] {
            let transitional = || ArcusOrder {
                cancel_reason: Some(reason.into()),
                ..canceled()
            };
            assert!(check_cancel(Some(&canceled()), &[transitional()]).is_err());
            assert!(check_cancel(Some(&transitional()), &[canceled()]).is_err());
            assert!(check_cancel(None, &[canceled(), transitional()]).is_err());
            let mut anonymous = transitional();
            anonymous.client_id = None;
            assert!(check_cancel(None, &[anonymous, canceled()]).is_err());
            let mut unrelated = transitional();
            unrelated.order_id = "unrelated".into();
            unrelated.client_id = None;
            assert!(
                check_cancel(Some(&canceled()), &[unrelated])
                    .unwrap()
                    .is_some()
            );
        }
        let hist_canceled = canceled();
        assert!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[hist_canceled],
                std::slice::from_ref(&valid_sell_fill),
                d("-1.0"),
            )
            .is_err()
        );

        let wrong_mkt_fill = ArcusFill {
            market_id: 99,
            ..mk_fill(d("1.0"), intent.limit_price)
        };
        assert!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                &[wrong_mkt_fill],
                d("-1.0"),
            )
            .is_err()
        );

        let empty_trade_id_fill = ArcusFill {
            trade_id: "   ".into(),
            ..mk_fill(d("1.0"), intent.limit_price)
        };
        assert!(
            verify_arcus_leg_terminal(
                &intent,
                &accepted,
                Some(&arc_order),
                &[],
                &[],
                &[empty_trade_id_fill],
                d("-1.0"),
            )
            .is_err()
        );
    }

    #[test]
    fn classify_shutdown_distinguishes_clean_open_orders_residual_and_cancel_unknown() {
        assert_eq!(
            classify_shutdown(true, Ok((0, 0)), Ok((Decimal::ZERO, Decimal::ZERO))),
            ShutdownDisposition::Clean
        );
        assert_eq!(
            classify_shutdown(true, Ok((0, 0)), Ok((d("0.5"), d("-0.5")))),
            ShutdownDisposition::ResidualPosition {
                inv_arc: d("0.5"),
                inv_xyz: d("-0.5"),
            }
        );
        assert!(matches!(
            classify_shutdown(true, Ok((1, 0)), Ok((Decimal::ZERO, Decimal::ZERO))),
            ShutdownDisposition::OpenOrdersRemaining {
                open_orders_arcus: 1,
                open_orders_hl: 0,
                ..
            }
        ));
        assert!(matches!(
            classify_shutdown(false, Ok((0, 0)), Ok((Decimal::ZERO, Decimal::ZERO))),
            ShutdownDisposition::CancelUnknown {
                cancel_ok: false,
                ..
            }
        ));
    }

    #[test]
    fn journal_keeps_prior_blocking_shutdown_across_subsequent_residual_position() {
        let dir = std::env::temp_dir().join(format!("aleph-basis-jtest-{}", uuid::Uuid::new_v4()));
        let path = dir.join("journal.ndjson");
        let journal = BasisJournal::open_and_check_restart(path.clone()).unwrap();
        journal
            .append(&BasisJournalEvent::SessionStart {
                network: "mainnet".into(),
                arcus_symbol: "ANT-USD".into(),
                hl_coin: "xyz:ANT".into(),
                dry_run: true,
                journal_ms: 900,
            })
            .unwrap();
        journal
            .append(&BasisJournalEvent::ShutdownUnverified {
                reason: "cancel_unknown".into(),
                cancel_ok: false,
                open_orders_arcus: None,
                open_orders_hl: None,
                inv_arc: None,
                inv_xyz: None,
                journal_ms: 1_000,
            })
            .unwrap();
        journal
            .append(&BasisJournalEvent::ShutdownUnverified {
                reason: "residual_position".into(),
                cancel_ok: true,
                open_orders_arcus: Some(0),
                open_orders_hl: Some(0),
                inv_arc: Some(d("0.5")),
                inv_xyz: Some(d("-0.5")),
                journal_ms: 2_000,
            })
            .unwrap();

        let err = BasisJournal::check_clean_restart(&path).unwrap_err();
        assert!(err.to_string().contains("prior shutdown unverified"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quantize_shared_base_qty_uses_exact_lcm_for_non_divisible_steps() {
        // 0.003 vs hl_sz_decimals=2 (0.01) has LCM = 0.03 -> 1.00 quantizes down to 0.99 (valid on HL!).
        let q = quantize_shared_base_qty(d("1.00"), d("0.003"), 2).unwrap();
        assert_eq!(q, d("0.99"));
        assert!((q % d("0.003")).is_zero());

        let hl_asset = HlPerpAsset {
            name: "xyz:TEST".into(),
            sz_decimals: 2,
            max_leverage: 10,
            is_delisted: false,
            growth_mode: None,
            deployer_fee_scale: None,
        };
        let order = crate::exchanges::hyperliquid::PerpOrder {
            is_buy: true,
            limit_price: d("100.0"),
            size: q,
            reduce_only: false,
            time_in_force: crate::exchanges::hyperliquid::TimeInForce::Ioc,
            client_order_id: None,
        };
        assert!(hl_asset.validate_order(&order).is_ok());

        // ANT-USD (step 0.000001) with sz_decimals=2 (0.01) quantizes onto 0.01.
        assert_eq!(
            quantize_shared_base_qty(d("1.239"), d("0.000001"), 2).unwrap(),
            d("1.23")
        );
    }

    #[test]
    fn engine_enforces_hl_min_notional_arcus_min_notional_and_unhedgeable_residual_halt() {
        let mut cfg = test_config();
        cfg.persist_ms = 0;
        cfg.take_fraction = 0.5;
        cfg.residual_policy = ResidualRecoveryPolicy::PreferHedgeVenue;
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        engine.set_constraints(VenueOrderConstraints {
            arcus_step_size: d("0.01"),
            arcus_min_order_size: d("0.1"),
            arcus_min_order_notional_usd: 5.0,
            hl_sz_decimals: 2,
            hl_min_order_notional_usd: 10.0,
        });
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();

        // Thin depth caps trade to 0.08 ANT (~$8): passes $5 old floor, MUST fail HL $10 / 0.1 min size!
        let a_thin = arc_book(1_000, "99.90", "99.92", "0.08");
        let x_thin = xyz_book(1_000, &[("100.10", "5.0")], &[("100.12", "5.0")]);
        assert_eq!(
            engine.on_books(1_000, &a_thin, &x_thin, 1_000, &guard, true),
            BasisAction::Hold {
                reason: "thin_entry_book"
            }
        );

        // 0.09 ANT @ ~$100 = $9 (< $10 HL min) passes min_order_size=0.05 or not; test $9 vs $10 specifically.
        engine.set_constraints(VenueOrderConstraints {
            arcus_step_size: d("0.01"),
            arcus_min_order_size: d("0.01"),
            arcus_min_order_notional_usd: 15.0,
            hl_sz_decimals: 2,
            hl_min_order_notional_usd: 10.0,
        });
        let a_sub_arc = arc_book(1_100, "99.90", "99.92", "0.24"); // take_fraction=0.5 => 0.12 ($12 >= $10 HL min, < $15 Arcus min!)
        assert_eq!(
            engine.on_books(1_100, &a_sub_arc, &x_thin, 1_100, &guard, true),
            BasisAction::Hold {
                reason: "entry_below_venue_min"
            }
        );

        // Residual: unhedged +0.05 ANT (~$5 < $10) with inv_xyz=0 (non-reduce-only) -> permanent halt!
        engine.set_constraints(VenueOrderConstraints::default());
        engine.reconcile_positions(d("0.05"), Decimal::ZERO, 1_200, 1_200, 1_200);
        let a_ok = arc_book(1_300, "99.90", "99.92", "5.0");
        let x_ok = xyz_book(1_300, &[("100.10", "5.0")], &[("100.12", "5.0")]);
        assert_eq!(
            engine.on_books(1_300, &a_ok, &x_ok, 1_300, &guard, true),
            BasisAction::Hold {
                reason: "residual_below_hl_min_notional"
            }
        );
        assert_eq!(
            engine.residual_blocked(),
            Some("residual_below_hl_min_notional")
        );

        // Sub-lot residual (< 0.01 lot when sz_decimals=2) -> permanent halt!
        engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, 1_420, 1_420, 1_420);
        engine.reconcile_positions(d("0.004"), Decimal::ZERO, 1_450, 1_450, 1_450);
        assert_eq!(
            engine.on_books(1_500, &a_ok, &x_ok, 1_500, &guard, true),
            BasisAction::Hold {
                reason: "residual_below_hl_min_lot"
            }
        );
        assert_eq!(engine.residual_blocked(), Some("residual_below_hl_min_lot"));

        // Reset residual episode to flat before testing an independent reduce-only residual scenario.
        engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, 1_580, 1_580, 1_580);
        // Reduce-only residual < $10 (but >= 1 lot): HL closes existing long position from +0.05 -> 0!
        engine.reconcile_positions(Decimal::ZERO, d("0.05"), 1_600, 1_600, 1_600);
        let a_red = arc_book(1_700, "99.90", "99.92", "5.0");
        let x_red = xyz_book(1_700, &[("100.10", "5.0")], &[("100.12", "5.0")]);
        match engine.on_books(1_700, &a_red, &x_red, 1_700, &guard, true) {
            BasisAction::HedgeResidualXyz {
                is_buy,
                qty,
                reduce_only,
                ..
            } => {
                assert!(!is_buy);
                assert_eq!(qty, d("0.05"));
                assert!(reduce_only);
            }
            other => panic!("expected reduce_only HedgeResidualXyz, got {other:?}"),
        }
        assert_eq!(engine.residual_blocked(), None);
    }

    #[test]
    fn engine_checks_venue_source_timestamps_independently_of_receipt_time() {
        let mut cfg = test_config();
        cfg.persist_ms = 0;
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();

        // Stale Arcus venue source_ms (> max_arcus_book_age_ms + max_venue_clock_skew_ms) even with fresh receipt_ms!
        let mut a_stale_src = arc_book(10_000, "99.90", "99.92", "10");
        a_stale_src.source_ms = 7_000; // 3_000ms behind now_ms=10_000 (> 250 + 2000)
        let x_fresh = xyz_book(10_000, &[("100.10", "10")], &[("100.12", "10")]);
        assert_eq!(
            engine.on_books(10_000, &a_stale_src, &x_fresh, 10_000, &guard, true),
            BasisAction::Hold {
                reason: "stale_arcus_source_book"
            }
        );

        // Stale HL bbo.timestamp_ms even when xyz_rx_ms == now_ms!
        let a_fresh = arc_book(10_000, "99.90", "99.92", "10");
        let x_stale_src = xyz_book(2_000, &[("100.10", "10")], &[("100.12", "10")]);
        assert_eq!(
            engine.on_books(10_000, &a_fresh, &x_stale_src, 10_000, &guard, true),
            BasisAction::Hold {
                reason: "stale_xyz_source_book"
            }
        );

        // Future timestamp beyond clock-skew tolerance fails closed.
        let mut a_future = arc_book(10_000, "99.90", "99.92", "10");
        a_future.source_ms = 12_500;
        assert_eq!(
            engine.on_books(10_000, &a_future, &x_fresh, 10_000, &guard, true),
            BasisAction::Hold {
                reason: "invalid_arcus_source_time"
            }
        );
    }

    #[test]
    fn engine_rejects_zero_or_future_eval_and_receipt_timestamps() {
        let mut cfg = test_config();
        cfg.persist_ms = 0;
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();

        let a_valid = arc_book(10_000, "99.90", "99.92", "10");
        let x_valid = xyz_book(10_000, &[("100.10", "10")], &[("100.12", "10")]);
        assert_eq!(cfg.book_problem(10_000, &a_valid, &x_valid, 10_000), None);

        // Zero eval clock fails closed even with otherwise valid books.
        assert_eq!(
            engine.on_books(0, &a_valid, &x_valid, 10_000, &guard, true),
            BasisAction::Hold {
                reason: "invalid_eval_time"
            }
        );

        // Uninitialized zero Arcus receipt_ms fails closed even when now_ms < max_arcus_book_age_ms.
        let mut a_zero_rx = arc_book(100, "99.90", "99.92", "10");
        a_zero_rx.receipt_ms = 0;
        let x_early = xyz_book(100, &[("100.10", "10")], &[("100.12", "10")]);
        assert_eq!(
            engine.on_books(100, &a_zero_rx, &x_early, 100, &guard, true),
            BasisAction::Hold {
                reason: "invalid_arcus_receipt_time"
            }
        );

        // Future local Arcus receipt_ms fails closed rather than saturating age to zero.
        let mut a_future_rx = arc_book(10_000, "99.90", "99.92", "10");
        a_future_rx.receipt_ms = 10_001;
        assert_eq!(
            engine.on_books(10_000, &a_future_rx, &x_valid, 10_000, &guard, true),
            BasisAction::Hold {
                reason: "invalid_arcus_receipt_time"
            }
        );

        // Uninitialized zero or future local HL/xyz receipt_ms fails closed too.
        let a_early = arc_book(100, "99.90", "99.92", "10");
        assert_eq!(
            engine.on_books(100, &a_early, &x_early, 0, &guard, true),
            BasisAction::Hold {
                reason: "invalid_xyz_receipt_time"
            }
        );
        assert_eq!(
            engine.on_books(10_000, &a_valid, &x_valid, 10_001, &guard, true),
            BasisAction::Hold {
                reason: "invalid_xyz_receipt_time"
            }
        );
    }

    #[test]
    fn arcus_leg_pnl_tracker_drives_combined_daily_loss_guard() {
        let mut tracker = ArcusLegPnlTracker::new(Decimal::ZERO, None);
        tracker.record_fill(true, d("2.0"), d("100.0"), 0.0005); // +2 @ 100, fee = $0.10
        assert_eq!(tracker.position(), d("2.0"));
        assert_eq!(tracker.avg_cost(), d("100.0"));

        // Arcus mid drops to $85 (-$30 unrealized - $0.10 fee = -$30.10) while HL equity delta is $0.
        let est = tracker.estimated_total_pnl_usd(85.0).unwrap();
        assert!((est - (-30.10)).abs() < 1e-9);
        let combined = combined_guard_equity_usd(500.0, 0.0, Some(est));
        assert!((combined - 469.90).abs() < 1e-9);

        let mut guard = DailyLossGuard::open(None, 0.05, 500.0, 100).unwrap(); // budget $25
        let err = guard.check(combined, 100).unwrap_err();
        assert!(err.to_string().contains("daily loss limit breached"));
        assert_eq!(guard.risk_scale(), 0.0); // halted!

        // Partial close realizes loss cleanly and flips when crossing zero.
        tracker.record_fill(false, d("3.0"), d("90.0"), 0.0005);
        assert_eq!(tracker.position(), d("-1.0"));
        assert_eq!(tracker.avg_cost(), d("90.0"));
        assert!((tracker.realized_pnl_usd() - (-20.0)).abs() < 1e-9);
    }

    #[test]
    fn config_validates_order_budget_defaults_and_bounds() {
        let base_toml = include_str!("../../config.arcus_xyz_basis.example.toml");
        let parsed: ArcusXyzBasisConfig = toml::from_str(base_toml).unwrap();
        assert_eq!(parsed.order_budget, OrderBudgetConfig::default());
        assert!(parsed.validate().is_ok());

        let without_budget = base_toml.split("[order_budget]").next().unwrap();
        let omitted: ArcusXyzBasisConfig = toml::from_str(without_budget).unwrap();
        assert_eq!(omitted.order_budget, OrderBudgetConfig::default());
        assert!(omitted.validate().is_ok());

        let mut bad = test_config();
        bad.order_budget.entry_soft_cap_pct = 0;
        assert!(bad.validate().is_err());

        let mut bad_halt = test_config();
        bad_halt
            .order_budget
            .max_consecutive_rate_limits_before_halt = 0;
        assert!(bad_halt.validate().is_err());

        let unknown_field = format!("{without_budget}\n[order_budget]\nunknown_key = 1\n");
        assert!(toml::from_str::<ArcusXyzBasisConfig>(&unknown_field).is_err());
    }

    #[test]
    fn config_validates_tail_risk_defaults_and_bounds() {
        let base_toml = include_str!("../../config.arcus_xyz_basis.example.toml");
        let parsed: ArcusXyzBasisConfig = toml::from_str(base_toml).unwrap();
        assert_eq!(parsed.tail_risk, TailRiskConfig::default());
        assert!(parsed.validate().is_ok());

        let without_tail = base_toml.split("[tail_risk]").next().unwrap();
        let omitted: ArcusXyzBasisConfig = toml::from_str(without_tail).unwrap();
        assert_eq!(omitted.tail_risk, TailRiskConfig::default());
        assert!(omitted.validate().is_ok());

        let mut bad = test_config();
        bad.tail_risk.halt_margin_util = bad.tail_risk.reduce_only_margin_util;
        assert!(bad.validate().is_err());

        let unknown_field = format!("{without_tail}\n[tail_risk]\nunknown_key = 1\n");
        assert!(toml::from_str::<ArcusXyzBasisConfig>(&unknown_field).is_err());
    }

    #[test]
    fn tail_risk_supervisor_escalates_margin_and_liquidation_distance_fail_closed() {
        use crate::strategy::tail_risk::TailRiskAction;

        let cfg = TailRiskConfig::default();

        // Unknown / flat liquidation_px keeps liquidation distance as None and stays Normal when margin is healthy.
        let mut flat_state = hl_state("xyz:ANT", "0", 1_700_000_000_000);
        assert_eq!(
            parse_hl_market_liquidation_px(&flat_state, "xyz:ANT").unwrap(),
            None
        );
        assert_eq!(
            liquidation_distance_bps(Decimal::ZERO, d("100"), Some(d("80"))),
            None
        );
        let healthy =
            evaluate_hl_basis_tail_risk(1_700_000_000_000, 1000.0, 200.0, None, &cfg).unwrap();
        assert_eq!(healthy.action, TailRiskAction::Normal);

        // Authoritative liquidationPx present on non-zero short position.
        flat_state.asset_positions[0].position.szi = "-10".into();
        flat_state.asset_positions[0].position.liquidation_px = Some("102.5".into());
        let liq_px = parse_hl_market_liquidation_px(&flat_state, "xyz:ANT").unwrap();
        assert_eq!(liq_px, Some(d("102.5")));
        let dist_bps = liquidation_distance_bps(d("-10"), d("100"), liq_px).unwrap();
        assert!((dist_bps - 250.0).abs() < 1e-6);

        // <= 300 bps liquidation distance -> ReduceOnly.
        let liq_reduce =
            evaluate_hl_basis_tail_risk(1_700_000_000_000, 1000.0, 200.0, Some(dist_bps), &cfg)
                .unwrap();
        assert_eq!(liq_reduce.action, TailRiskAction::ReduceOnly);
        assert!(
            liq_reduce
                .reasons
                .contains(&"liq_buffer_reduce_only:hyperliquid".to_string())
        );

        // >= 70% margin utilization -> ReduceOnly.
        let margin_reduce =
            evaluate_hl_basis_tail_risk(1_700_000_000_000, 1000.0, 700.0, None, &cfg).unwrap();
        assert_eq!(margin_reduce.action, TailRiskAction::ReduceOnly);

        // >= 85% margin utilization -> HaltAndFlatten.
        let margin_halt =
            evaluate_hl_basis_tail_risk(1_700_000_000_000, 1000.0, 850.0, None, &cfg).unwrap();
        assert_eq!(margin_halt.action, TailRiskAction::HaltAndFlatten);

        // <= 120 bps or crossed liquidation price -> 0.0 bps -> HaltAndFlatten.
        let crossed_bps = liquidation_distance_bps(d("5"), d("99"), Some(d("100"))).unwrap();
        assert_eq!(crossed_bps, 0.0);
        let liq_halt =
            evaluate_hl_basis_tail_risk(1_700_000_000_000, 1000.0, 200.0, Some(crossed_bps), &cfg)
                .unwrap();
        assert_eq!(liq_halt.action, TailRiskAction::HaltAndFlatten);

        // NaN inputs fail closed with Err.
        assert!(
            evaluate_hl_basis_tail_risk(1_700_000_000_000, f64::NAN, 200.0, None, &cfg).is_err()
        );
    }

    #[test]
    fn hl_market_preflight_enforces_growth_mode_delisted_and_fee_scale() {
        let cfg = test_config();
        let make_market =
            |growth_mode: Option<&str>, is_delisted: bool, fee_scale: Option<&str>| HlPerpMarket {
                asset_id: 110_000,
                asset: HlPerpAsset {
                    name: "xyz:ANT".into(),
                    sz_decimals: 2,
                    max_leverage: 10,
                    is_delisted,
                    growth_mode: growth_mode.map(str::to_owned),
                    deployer_fee_scale: fee_scale.map(str::to_owned),
                },
                collateral_token: Some(0),
                mark_price: d("100"),
                oracle_price: d("100"),
                hourly_funding: Decimal::ZERO,
                open_interest: d("1000"),
            };

        assert!(
            validate_hl_market_preflight(&make_market(Some("enabled"), false, Some("1.0")), &cfg)
                .is_ok()
        );
        assert!(validate_hl_market_preflight(&make_market(None, false, None), &cfg).is_err());
        assert!(
            validate_hl_market_preflight(&make_market(Some("disabled"), false, None), &cfg)
                .is_err()
        );
        assert!(
            validate_hl_market_preflight(&make_market(Some("enabled"), true, None), &cfg).is_err()
        );
        assert!(
            validate_hl_market_preflight(&make_market(Some("enabled"), false, Some("1.5")), &cfg)
                .is_err()
        );
        assert!(
            validate_hl_market_preflight(&make_market(Some("enabled"), false, Some("bad")), &cfg)
                .is_err()
        );

        let mut relaxed = cfg.clone();
        relaxed.require_hl_growth_mode = Some(false);
        assert!(validate_hl_market_preflight(&make_market(None, false, None), &relaxed).is_ok());
    }

    #[test]
    fn oracle_divergence_breaker_blocks_entries_above_threshold_and_fails_closed() {
        let (ok_div, ok_act) =
            evaluate_oracle_divergence_bps(d("100.10"), d("100.00"), 25.0).unwrap();
        assert!((ok_div - 10.0).abs() < 1e-6);
        assert_eq!(ok_act, TailRiskAction::Normal);

        let (bad_div, bad_act) =
            evaluate_oracle_divergence_bps(d("100.30"), d("100.00"), 25.0).unwrap();
        assert!((bad_div - 30.0).abs() < 1e-6);
        assert_eq!(bad_act, TailRiskAction::ReduceOnly);

        assert!(evaluate_oracle_divergence_bps(Decimal::ZERO, d("100"), 25.0).is_err());
        assert!(evaluate_oracle_divergence_bps(d("100"), Decimal::ZERO, 25.0).is_err());
        assert!(evaluate_oracle_divergence_bps(d("100"), d("100"), f64::NAN).is_err());
    }

    #[test]
    fn optional_kalman_basis_filter_gates_non_stationary_entries_and_triggers_time_stop() {
        let mut cfg = zero_fee_test_config();
        cfg.persist_ms = 0;
        cfg.entry_bp = 5.0;
        cfg.kalman_basis = Some(KalmanBasisConfig {
            ou_window: 16,
            ou_min_samples: 6,
            min_dislocation_bps: 3.0,
            max_dislocation_bps: 30.0,
            max_hold_ms_cap: 60_000,
            ..KalmanBasisConfig::default()
        });
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        let guard =
            DailyLossGuard::open(None, 0.05, 1_000.0, crate::daily_loss::utc_day_now()).unwrap();

        // Warm-up sample with large executable edge is blocked by Kalman OU stationarity gate.
        let arc0 = arc_book(10_000, "99.90", "99.91", "10");
        let xyz0 = xyz_book(10_000, &[("100.10", "10")], &[("100.12", "10")]);
        let act0 = engine.on_books(10_000, &arc0, &xyz0, 10_000, &guard, true);
        assert_eq!(
            act0,
            BasisAction::Hold {
                reason: "kalman_ou_entry_blocked"
            }
        );

        // Feed stationary oscillating series around alpha ~ 0 bps so OU becomes stationary.
        for i in 1..=10_u64 {
            let t = 10_000 + i * 500;
            let xyz_mid = if i % 2 == 0 { "100.01" } else { "99.99" };
            let xyz_ask = if i % 2 == 0 { "100.02" } else { "100.00" };
            let a = arc_book(t, "99.995", "100.005", "10");
            let x = xyz_book(t, &[(xyz_mid, "10")], &[(xyz_ask, "10")]);
            let _ = engine.on_books(t, &a, &x, t, &guard, true);
        }
        // Stationary negative basis dislocation (`arc < xyz`) admits Buy Arcus / Sell xyz.
        let t_entry = 16_000;
        let arc_in = arc_book(t_entry, "99.89", "99.90", "10");
        let xyz_in = xyz_book(t_entry, &[("100.00", "10")], &[("100.01", "10")]);
        let act_in = engine.on_books(t_entry, &arc_in, &xyz_in, t_entry, &guard, true);
        assert!(matches!(
            act_in,
            BasisAction::EnterPairIoc {
                direction_arcus_buy: true,
                ..
            }
        ));

        // Carry position past Kalman `max_hold_ms_cap` -> triggers timed_out exit even before max_hold_ms.
        engine.reconcile_positions(d("2"), d("-2"), t_entry, t_entry, t_entry);
        let t_stop = t_entry + 65_000;
        let arc_hold = arc_book(t_stop, "99.89", "99.90", "10");
        let xyz_hold = xyz_book(t_stop, &[("100.00", "10")], &[("100.01", "10")]);
        let act_exit = engine.on_books(t_stop, &arc_hold, &xyz_hold, t_stop, &guard, true);
        assert!(matches!(
            act_exit,
            BasisAction::ExitPairIoc {
                timed_out: true,
                ..
            }
        ));
    }

    #[test]
    fn engine_adl_delta_breaker_triggers_emergency_reduce_and_200ms_halt() {
        let cfg = test_config();
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        engine.reconcile_positions(d("10"), d("-10"), 1_000, 1_000, 1_000);
        assert!(matches!(
            engine.evaluate_adl_delta(1_050).unwrap(),
            AdlDeltaAction::Balanced { .. }
        ));
        assert_eq!(engine.unplanned_residual_since_ms(), None);

        // Venue ADL shrinks xyz leg from -10 to -9 (10% unhedged > 1%).
        engine.reconcile_positions(d("10"), d("-9"), 2_000, 2_000, 2_000);
        assert_eq!(engine.unplanned_residual_since_ms(), Some(2_000));
        match engine.evaluate_adl_delta(2_050).unwrap() {
            AdlDeltaAction::EmergencyReduceLeg {
                leg,
                is_buy,
                qty_base,
                reduce_only,
                within_response_sla,
                ..
            } => {
                assert_eq!(leg, crate::strategy::tail_risk::PairedLeg::Primary);
                assert!(!is_buy);
                assert!(reduce_only);
                assert!((qty_base - 1.0).abs() < 1e-9);
                assert!(within_response_sla);
            }
            other => panic!("expected EmergencyReduceLeg, got {other:?}"),
        }

        // Unhealed beyond 200ms escalates to HaltAndFlatten.
        assert!(matches!(
            engine.evaluate_adl_delta(2_250).unwrap(),
            AdlDeltaAction::HaltAndFlatten { .. }
        ));

        // Healing back to balanced resets unplanned timer.
        engine.reconcile_positions(d("9"), d("-9"), 2_300, 2_300, 2_300);
        assert_eq!(engine.unplanned_residual_since_ms(), None);
        assert!(matches!(
            engine.evaluate_adl_delta(2_310).unwrap(),
            AdlDeltaAction::Balanced { .. }
        ));
    }

    #[test]
    fn config_validates_adl_delta_breaker_and_shm_feed_defaults() {
        let base_toml = include_str!("../../config.arcus_xyz_basis.example.toml");
        let parsed: ArcusXyzBasisConfig = toml::from_str(base_toml).unwrap();
        assert_eq!(parsed.adl_delta_breaker, AdlDeltaBreakerConfig::default());
        assert!(parsed.effective_require_hl_growth_mode());
        assert_eq!(parsed.max_hl_deployer_fee_scale, 1.0);
        assert_eq!(parsed.max_oracle_divergence_bps, 25.0);
        assert!(!parsed.shm_book_feed.enabled);
        assert!(parsed.validate().is_ok());

        let mut bad_shm = test_config();
        bad_shm.shm_book_feed.arcus_exchange_id = bad_shm.shm_book_feed.hl_exchange_id;
        assert!(bad_shm.validate().is_err());
    }

    #[test]
    fn config_rejects_adl_halt_sla_shorter_than_poll_interval() {
        let mut cfg = test_config();
        assert!(cfg.validate().is_ok());
        // A halt SLA below the poll interval makes the reduce-only response tier unreachable:
        // the residual is re-observed only after one poll, already past the halt ceiling.
        cfg.poll_interval_ms = cfg.adl_delta_breaker.halt_sla_ms + 1;
        // keep account_refresh >= poll so only the ADL/poll guard trips
        cfg.account_refresh_interval_ms = cfg.poll_interval_ms;
        assert!(cfg.validate().is_err());
        // Equal is acceptable (halt ceiling spans exactly one observation cycle).
        cfg.poll_interval_ms = cfg.adl_delta_breaker.halt_sla_ms;
        cfg.account_refresh_interval_ms = cfg.poll_interval_ms;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn config_rejects_oracle_age_shorter_than_poll_interval() {
        let mut cfg = test_config();
        assert!(cfg.validate().is_ok());
        cfg.max_oracle_age_ms = cfg.poll_interval_ms - 1;
        assert!(cfg.validate().is_err());
        cfg.max_oracle_age_ms = cfg.poll_interval_ms;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn wp1a_arcus_xyz_characterization_matches_frozen_baseline() {
        use crate::strategy::basis_core::wp1_shared_fixtures::*;

        let mut cfg = zero_fee_test_config();
        cfg.persist_ms = 0;
        cfg.take_fraction = 1.0;
        cfg.residual_policy = ResidualRecoveryPolicy::PreferHedgeVenue;
        cfg.post_trade_refresh_lock = true;
        let constraints = VenueOrderConstraints {
            arcus_step_size: dec("0.01"),
            arcus_min_order_size: dec("0.01"),
            arcus_min_order_notional_usd: 5.0,
            hl_sz_decimals: 2,
            hl_min_order_notional_usd: 10.0,
        };
        let to_arc_hl = |f: SharedTickInput| -> (ArcusBookSnapshot, ValidatedBook, u64) {
            let arc = ArcusBookSnapshot {
                source_ms: f.primary_source_ms,
                receipt_ms: f.primary_receipt_ms,
                bid_px: dec(f.primary_bid),
                bid_sz: dec(f.primary_bid_sz),
                ask_px: dec(f.primary_ask),
                ask_sz: dec(f.primary_ask_sz),
            };
            let hl = xyz_book(
                f.hedge_source_ms,
                &[(f.hedge_bid, f.hedge_bid_sz)],
                &[(f.hedge_ask, f.hedge_ask_sz)],
            );
            (arc, hl, f.hedge_receipt_ms)
        };
        let guard = healthy_guard();

        // 1. Entry (+20 bp) -> ArcusXyzBasisEngine takes full clip (4.98) without fee deduction.
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        engine.set_constraints(constraints);
        let f_entry = fixture_entry_20bp();
        let (a, x, x_rx) = to_arc_hl(f_entry);
        match engine.on_books(f_entry.now_ms, &a, &x, x_rx, &guard, true) {
            BasisAction::EnterPairIoc {
                direction_arcus_buy,
                qty,
                raw_edge_bp,
                req_edge_bp,
                brake_scale,
                ..
            } => {
                assert!(direction_arcus_buy);
                assert_eq!(qty, d("4.98"));
                assert!((raw_edge_bp - 20.0).abs() < 1e-6);
                assert!((req_edge_bp - 10.0).abs() < 1e-6);
                assert_eq!(brake_scale, 1.0);
            }
            other => panic!("expected EnterPairIoc, got {other:?}"),
        }

        // 2. Leung-Li structural cap (+45 bp > 35 bp).
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        engine.set_constraints(constraints);
        let f_ll = fixture_leung_li_45bp();
        let (a, x, x_rx) = to_arc_hl(f_ll);
        assert_eq!(
            engine.on_books(f_ll.now_ms, &a, &x, x_rx, &guard, true),
            BasisAction::Hold {
                reason: "leung_li_structural_cap"
            }
        );

        // 3. Asymmetric ladder penalty (10 units open -> req = 10.67 bp > 10.5 bp).
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        engine.set_constraints(constraints);
        engine.reconcile_positions(d("10"), d("-10"), 1_000, 1_000, 1_000);
        let f_lad = fixture_ladder_10_5bp();
        let (a, x, x_rx) = to_arc_hl(f_lad);
        assert_eq!(
            engine.on_books(f_lad.now_ms, &a, &x, x_rx, &guard, true),
            BasisAction::Hold {
                reason: "below_entry_threshold"
            }
        );

        // 4. Exit reversal (+2 arc, -2 xyz -> closes 2 units).
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        engine.set_constraints(constraints);
        engine.reconcile_positions(d("2"), d("-2"), 1_000, 1_000, 1_000);
        let f_exit = fixture_exit_reversal();
        let (a, x, x_rx) = to_arc_hl(f_exit);
        assert!(matches!(
            engine.on_books(f_exit.now_ms, &a, &x, x_rx, &guard, true),
            BasisAction::ExitPairIoc {
                direction_arcus_buy: false,
                qty,
                timed_out: false,
                ..
            } if qty == d("2")
        ));

        // 5. Unhedged residual (+5 arc, -2 xyz): DIFF vs BasisCoreEngine!
        // ArcusXyzBasisEngine emits HedgeResidualXyz (sell 3 on xyz, reduce_only=false).
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        engine.set_constraints(constraints);
        engine.reconcile_positions(d("5"), d("-2"), 9_950, 9_950, 9_950);
        let (a, x, x_rx) = to_arc_hl(f_entry);
        assert!(matches!(
            engine.on_books(f_entry.now_ms, &a, &x, x_rx, &guard, true),
            BasisAction::HedgeResidualXyz {
                is_buy: false,
                qty,
                reduce_only: false,
                ..
            } if qty == d("3")
        ));

        // 6. Stale primary/Arcus book (300 ms > 250 ms).
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        engine.set_constraints(constraints);
        let f_stale = fixture_stale_primary();
        let (a, x, x_rx) = to_arc_hl(f_stale);
        assert_eq!(
            engine.on_books(f_stale.now_ms, &a, &x, x_rx, &guard, true),
            BasisAction::Hold {
                reason: "stale_arcus_book"
            }
        );

        // 7. Daily loss halted.
        let halted = breached_guard();
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        engine.set_constraints(constraints);
        let (a, x, x_rx) = to_arc_hl(f_entry);
        assert_eq!(
            engine.on_books(f_entry.now_ms, &a, &x, x_rx, &halted, true),
            BasisAction::Hold {
                reason: "daily_loss_halted"
            }
        );
    }

    #[test]
    fn wp1b_entry_gate_deducts_four_leg_fees_and_enforces_zero_rebate() {
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();

        // 1. Default RWA level_0 + HL growth mode: 2.25 + 2.25 + 0.90 + 0.90 = 6.30 bp.
        // With entry_bp = 10.0, required raw edge is 16.30 bp.
        let mut rwa_cfg = test_config();
        rwa_cfg.persist_ms = 0;
        assert!((rwa_cfg.total_roundtrip_fee_bps() - 6.30).abs() < 1e-12);
        let mut engine = ArcusXyzBasisEngine::new(rwa_cfg).unwrap();

        // Just below threshold: 100.1629 / 100.0000 - 1 = 16.29 bp < 16.30 bp -> blocked.
        let arc_in = arc_book(10_000, "99.98", "100.0000", "20");
        let xyz_below = xyz_book(10_000, &[("100.1629", "20")], &[("100.18", "20")]);
        assert_eq!(
            engine.on_books(10_000, &arc_in, &xyz_below, 10_000, &guard, true),
            BasisAction::Hold {
                reason: "below_entry_threshold"
            }
        );

        // Just above threshold: 100.1631 / 100.0000 - 1 = 16.31 bp >= 16.30 bp -> admitted.
        let xyz_above = xyz_book(10_100, &[("100.1631", "20")], &[("100.18", "20")]);
        match engine.on_books(10_100, &arc_in, &xyz_above, 10_100, &guard, true) {
            BasisAction::EnterPairIoc { req_edge_bp, .. } => {
                assert!((req_edge_bp - 16.30).abs() < 1e-9);
            }
            other => panic!("expected EnterPairIoc, got {other:?}"),
        }

        // 2. ANT-USD custom fee schedule: 1.12 + 1.12 + 0.90 + 0.90 = 4.04 bp -> req = 14.04 bp.
        let mut ant_cfg = test_config();
        ant_cfg.persist_ms = 0;
        ant_cfg.arcus_entry_fee_bps = 1.12;
        ant_cfg.arcus_exit_fee_bps = 1.12;
        assert!((ant_cfg.total_roundtrip_fee_bps() - 4.04).abs() < 1e-12);
        let mut ant_engine = ArcusXyzBasisEngine::new(ant_cfg).unwrap();
        let xyz_ant_below = xyz_book(10_000, &[("100.1403", "20")], &[("100.16", "20")]);
        assert_eq!(
            ant_engine.on_books(10_000, &arc_in, &xyz_ant_below, 10_000, &guard, true),
            BasisAction::Hold {
                reason: "below_entry_threshold"
            }
        );
        let xyz_ant_above = xyz_book(10_100, &[("100.1405", "20")], &[("100.16", "20")]);
        match ant_engine.on_books(10_100, &arc_in, &xyz_ant_above, 10_100, &guard, true) {
            BasisAction::EnterPairIoc { req_edge_bp, .. } => {
                assert!((req_edge_bp - 14.04).abs() < 1e-9);
            }
            other => panic!("expected EnterPairIoc for ANT fee boundary, got {other:?}"),
        }

        // 3. Rebate must stay 0.0 and negative fees are rejected.
        let mut bad_rebate = test_config();
        bad_rebate.fee_rebate_bps = 0.5;
        assert!(bad_rebate.validate().is_err());
        let mut bad_neg = test_config();
        bad_neg.arcus_entry_fee_bps = -0.1;
        assert!(bad_neg.validate().is_err());
    }

    #[test]
    fn wp1c_unified_engine_parity_and_dynamic_session_regime() {
        use crate::strategy::basis_core::wp1_shared_fixtures::*;
        use crate::strategy::kalman_basis::KalmanBasisConfig;

        let mut cfg = test_config();
        cfg.persist_ms = 0;
        cfg.spread_cost_entry_coeff = 0.5;
        cfg.take_fraction = 0.5;
        cfg.residual_policy = ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg;
        let constraints = VenueOrderConstraints {
            arcus_step_size: dec("0.01"),
            arcus_min_order_size: dec("0.01"),
            arcus_min_order_notional_usd: 5.0,
            hl_sz_decimals: 2,
            hl_min_order_notional_usd: 10.0,
        };

        // 1. Unified engine parity across ArcusXyzBasisEngine and BasisCoreEngine on identical L2 depth & spread surcharge.
        let mut arc_eng = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        arc_eng.set_constraints(constraints);
        let mut core_eng = BasisCoreEngine::new(
            cfg.to_basis_core_config(),
            constraints.to_basis_leg_constraints(),
        )
        .unwrap();

        let guard = healthy_guard();
        let a = arc_book(10_000, "99.98", "100.00", "4.0");
        let x = xyz_book(10_000, &[("100.25", "4.0")], &[("100.27", "4.0")]);
        let p_norm = NormalizedLegBook::from_l1(
            10_000,
            10_000,
            dec("99.98"),
            dec("4.0"),
            dec("100.00"),
            dec("4.0"),
        )
        .unwrap();
        let h_norm = NormalizedLegBook::from_l1(
            10_000,
            10_000,
            dec("100.25"),
            dec("4.0"),
            dec("100.27"),
            dec("4.0"),
        )
        .unwrap();

        let arc_act = arc_eng.on_books(10_000, &a, &x, 10_000, &guard, true);
        let core_act = core_eng.on_books(crate::strategy::basis_core::BasisCoreBooksInput {
            now_ms: 10_000,
            primary: &p_norm,
            hedge: &h_norm,
            daily_loss: &guard,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: session_regime_at(10_000),
        });
        match (arc_act, core_act) {
            (
                BasisAction::EnterPairIoc {
                    qty: aq,
                    req_edge_bp: ar,
                    ..
                },
                BasisCoreAction::EnterPairIoc {
                    qty: cq,
                    req_edge_bp: cr,
                    ..
                },
            ) => {
                // Depth = 4.0 * take_fraction (0.5) = 2.0 (smaller than $500 clip = 4.98).
                assert_eq!(aq, d("2.0"));
                assert_eq!(aq, cq);
                assert!((ar - cr).abs() < 1e-12);
            }
            other => panic!("expected matching EnterPairIoc, got {other:?}"),
        }

        // 2. Adopted ADL surviving-leg reduce-only recovery (PreferReduceOnlySurvivingLeg) -> EmergencyReduceArcus -> HaltAndFlatten.
        arc_eng.reconcile_positions(d("5"), d("-3"), 10_100, 10_100, 10_100);
        let a_adl = arc_book(10_150, "99.98", "100.00", "4.0");
        let x_adl = xyz_book(10_150, &[("100.25", "4.0")], &[("100.27", "4.0")]);
        let act_adl = arc_eng.on_books(10_150, &a_adl, &x_adl, 10_150, &guard, true);
        assert!(matches!(
            act_adl,
            BasisAction::EmergencyReduceArcus {
                is_buy: false,
                qty,
                reduce_only: true,
                ..
            } if qty == d("2")
        ));
        arc_eng.reconcile_positions(d("5"), d("-3"), 10_100, 10_100, 10_100);
        let a_halt = arc_book(10_350, "99.98", "100.00", "4.0");
        let x_halt = xyz_book(10_350, &[("100.25", "4.0")], &[("100.27", "4.0")]);
        let act_halt = arc_eng.on_books(10_350, &a_halt, &x_halt, 10_350, &guard, true);
        assert!(matches!(act_halt, BasisAction::HaltAndFlatten { .. }));

        // 3. Dynamic session regime (NOT hardcoded SessionRegime::UsRth) propagates into KalmanBasisFilter!
        let mut k_cfg = zero_fee_test_config();
        k_cfg.persist_ms = 0;
        k_cfg.kalman_basis = Some(KalmanBasisConfig::default());
        let mut k_eng = ArcusXyzBasisEngine::new(k_cfg).unwrap();
        // 2026-01-15 14:30 UTC (UsRth) then 2026-01-15 21:00 UTC (PostMarket).
        let rth_ms = 1_768_487_400_000_u64;
        let post_ms = rth_ms + 23_400_000;
        let _ = k_eng.on_books(
            rth_ms,
            &arc_book(rth_ms, "99.98", "100.00", "5"),
            &xyz_book(rth_ms, &[("100.00", "5")], &[("100.02", "5")]),
            rth_ms,
            &guard,
            true,
        );
        assert_eq!(
            k_eng.last_kalman_snapshot().unwrap().regime,
            SessionRegime::UsRth
        );
        let _ = k_eng.on_books(
            post_ms,
            &arc_book(post_ms, "99.98", "100.00", "5"),
            &xyz_book(post_ms, &[("100.00", "5")], &[("100.02", "5")]),
            post_ms,
            &guard,
            true,
        );
        assert_eq!(
            k_eng.last_kalman_snapshot().unwrap().regime,
            SessionRegime::PostMarket
        );
    }

    #[test]
    fn wp3_slow_band_scan_gates_mtm_stop_and_protective_close_integrate_with_engine() {
        let mut cfg = test_config();
        cfg.persist_ms = 0;
        cfg.slow_band_enabled = true;
        cfg.scan_gates_enabled = true;
        cfg.min_protective_close_margin_bps = 1.0;
        cfg.max_mtm_equity_drawdown_pct = 0.05;
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();

        // Warmup (<60 minute buckets) blocks new opens even with a 20 bp spread.
        let t0 = 1_768_487_400_000_u64;
        let act_warm = engine.on_books(
            t0,
            &arc_book(t0, "99.89", "99.90", "5"),
            &xyz_book(t0, &[("100.10", "5")], &[("100.11", "5")]),
            t0,
            &guard,
            true,
        );
        assert!(matches!(
            act_warm,
            BasisAction::Hold {
                reason: "slow_band_warmup_exit_only"
            }
        ));

        // Feed 65 minute samples so slow_band warms up with stationary mean reversion,
        // then test asymmetric open pause after 2 hedge misses keeps exits active.
        for m in 1..=65_u64 {
            let tm = t0 + m * 60_000;
            let osc = if m % 2 == 0 { "100.04" } else { "99.96" };
            let _ = engine.on_books(
                tm,
                &arc_book(tm, "99.99", "100.00", "5"),
                &xyz_book(tm, &[(osc, "5")], &[(osc, "5")]),
                tm,
                &guard,
                true,
            );
        }
        let tp = t0 + 66 * 60_000;
        engine.record_hedge_miss((tp - 10_000) as i64);
        engine.record_hedge_miss((tp - 1_000) as i64);
        // Existing open position can still exit under asymmetric pause!
        engine.reconcile_positions(d("1.0"), d("-1.0"), tp, tp, tp);
        let exit_act = engine.on_books(
            tp + 10,
            &arc_book(tp + 10, "100.06", "100.07", "5"),
            &xyz_book(tp + 10, &[("99.99", "5")], &[("100.00", "5")]),
            tp + 10,
            &guard,
            true,
        );
        assert!(
            matches!(exit_act, BasisAction::ExitPairIoc { .. }),
            "{exit_act:?}"
        );

        // MTM equity stop loss (when opted in) anchors to session-start equity and trips HaltAndFlatten on drawdown.
        assert!(!engine.update_mtm_equity(1_000.0));
        assert!(engine.update_mtm_equity(940.0));
        let stop_act = engine.on_books(
            tp + 100,
            &arc_book(tp + 100, "100.06", "100.07", "5"),
            &xyz_book(tp + 100, &[("99.99", "5")], &[("100.00", "5")]),
            tp + 100,
            &guard,
            true,
        );
        assert!(matches!(
            stop_act,
            BasisAction::HaltAndFlatten { ref reason, .. } if reason == "mtm_equity_stop_loss"
        ));
    }

    #[test]
    fn wp3_dynamic_max_notional_caps_and_blocks_entries_while_allowing_exits() {
        let mut cfg = test_config();
        cfg.persist_ms = 0;
        cfg.clip_usd = 500.0;
        cfg.max_notional_usd = 2_000.0;
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        engine.set_constraints(VenueOrderConstraints {
            arcus_step_size: d("0.1"),
            arcus_min_order_size: d("0.1"),
            arcus_min_order_notional_usd: 5.0,
            hl_sz_decimals: 1,
            hl_min_order_notional_usd: 10.0,
        });
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();
        let t0 = 1_768_487_400_000_u64;

        // Dynamic cap = $150 restricts $500 clip down to <= 1.4 @ 100.08 (= $140.11 <= $150).
        engine.set_dynamic_max_notional_usd(Some(150.0));
        let act = engine.on_books(
            t0,
            &arc_book(t0, "99.89", "99.90", "10"),
            &xyz_book(t0, &[("100.10", "10")], &[("100.11", "10")]),
            t0,
            &guard,
            true,
        );
        match act {
            BasisAction::EnterPairIoc {
                qty,
                arcus_limit_px,
                xyz_limit_px,
                ..
            } => {
                let ref_px = arcus_limit_px.max(xyz_limit_px);
                assert!(qty > Decimal::ZERO && qty < d("2.0"));
                assert!((qty * ref_px) <= d("150.0"));
            }
            other => panic!("expected capped EnterPairIoc, got {other:?}"),
        }

        // When existing open position >= dynamic cap ($150), new entries are blocked.
        engine.reconcile_positions(d("2.0"), d("-2.0"), t0 + 10, t0 + 10, t0 + 10);
        let blocked = engine.on_books(
            t0 + 20,
            &arc_book(t0 + 20, "99.89", "99.90", "10"),
            &xyz_book(t0 + 20, &[("100.10", "10")], &[("100.11", "10")]),
            t0 + 20,
            &guard,
            true,
        );
        assert!(matches!(
            blocked,
            BasisAction::Hold {
                reason: "dynamic_equity_cap_reached"
            }
        ));

        // weight=0 dynamic cap (0.0) blocks opens via exit-only while permitting exits!
        engine.set_dynamic_max_notional_usd(Some(0.0));
        let exit_act = engine.on_books(
            t0 + 30,
            &arc_book(t0 + 30, "100.05", "100.06", "10"),
            &xyz_book(t0 + 30, &[("99.99", "10")], &[("100.00", "10")]),
            t0 + 30,
            &guard,
            true,
        );
        assert!(
            matches!(exit_act, BasisAction::ExitPairIoc { .. }),
            "{exit_act:?}"
        );
    }

    #[test]
    fn safe_opt_in_defaults_preserve_prefer_hedge_take_all_and_session_mtm_anchor() {
        let minimal_toml = r#"
network = "mainnet"
arcus_symbol = "ANT-USD"
hl_dex = "xyz"
hl_coin = "xyz:ANT"
entry_bp = 10.0
max_entry_bp = 35.0
persist_ms = 100
clip_usd = 50.0
max_notional_usd = 100.0
max_hold_ms = 7200000
max_arcus_book_age_ms = 250
max_hl_book_age_ms = 5000
allocated_capital_usd = 500.0
daily_loss_limit_pct = 0.05
canary_max_order_usd = 50.0
canary_max_total_notional_usd = 100.0
poll_interval_ms = 100
journal_path = "state/j.ndjson"
daily_loss_state_path = "state/d.json"
"#;
        let mut cfg: ArcusXyzBasisConfig = toml::from_str(minimal_toml).unwrap();
        assert_eq!(
            cfg.residual_policy,
            ResidualRecoveryPolicy::PreferHedgeVenue
        );
        assert!((cfg.take_fraction - 1.0).abs() < 1e-12);
        assert!((cfg.max_mtm_equity_drawdown_pct - 0.0).abs() < 1e-12);

        // Default MTM stop is disabled (opt-in only).
        let mut default_eng = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        assert!(!default_eng.update_mtm_equity(480.0));
        assert!(!default_eng.update_mtm_equity(300.0));

        // Opted-in MTM stop anchors to session-start equity (480.0), not historical allocated_capital_usd (500.0).
        cfg.max_mtm_equity_drawdown_pct = 0.03;
        let mut opted_eng = ArcusXyzBasisEngine::new(cfg).unwrap();
        assert!(!opted_eng.update_mtm_equity(480.0));
        assert!(!opted_eng.update_mtm_equity(470.0));
        assert!(opted_eng.update_mtm_equity(464.0));
    }

    #[test]
    fn arcus_xyz_cross_stablecoin_policy_uses_usdg_for_arcus_usdc_for_hl_and_enforces_depeg_guard()
    {
        use crate::venues::{
            CapabilityAssetScope, ExecutionTopology, audited_execution_capabilities,
        };

        let caps = audited_execution_capabilities();
        let arc_cap = caps
            .iter()
            .find(|c| {
                c.venue_id == "arcus"
                    && c.tier == "level_0"
                    && c.asset_scope == CapabilityAssetScope::Equity
            })
            .unwrap();
        let hl_cap = caps
            .iter()
            .find(|c| c.venue_id == "hyperliquid" && c.tier == "base")
            .unwrap();
        assert_eq!(arc_cap.settlement_currency, "USDG");
        assert_eq!(hl_cap.settlement_currency, "USDC");

        let arc_snap = arcus_margin_snapshot(1_000.0, 200.0, None);
        let hl_snap = hl_margin_snapshot(1_000.0, 200.0, None);
        assert_eq!(arc_snap.venue, "arcus");
        assert_eq!(arc_snap.collateral_asset, "USDG");
        assert_eq!(hl_snap.venue, "hyperliquid");
        assert_eq!(hl_snap.collateral_asset, "USDC");

        let now_ms = 1_795_200_000_000_u64;
        let cfg = TailRiskConfig::default();
        let check_eval =
            evaluate_arcus_xyz_topology_check(arc_cap, hl_cap, true, now_ms, &cfg).unwrap();
        assert_eq!(
            check_eval.topology,
            ExecutionTopology::ConcurrentProtectedIoc
        );
        assert_eq!(check_eval.action, TailRiskAction::Normal);

        // 35bp USDG depeg escalates to ReduceOnly.
        let depeg_pegs = [
            StablecoinPegSample {
                asset: "USDG".into(),
                price_usd: 0.9965,
                available_at_ms: now_ms - 500,
            },
            StablecoinPegSample {
                asset: "USDG".into(),
                price_usd: 1.0,
                available_at_ms: now_ms - 100,
            },
            StablecoinPegSample {
                asset: "USDC".into(),
                price_usd: 1.0,
                available_at_ms: now_ms - 500,
            },
            StablecoinPegSample {
                asset: "USDC".into(),
                price_usd: 1.0,
                available_at_ms: now_ms - 100,
            },
        ];
        let depeg_eval =
            evaluate_arcus_xyz_cross_stablecoin_tail_risk(CrossStablecoinTailRiskInput {
                arc_cap,
                hl_cap,
                dual_taker_required: true,
                now_ms,
                arc_equity_usd: 1_000.0,
                arc_margin_used_usd: 100.0,
                hl_equity_usd: 1_000.0,
                hl_margin_used_usd: 100.0,
                hl_liq_distance_bps: None,
                pegs: &depeg_pegs,
                tail_risk: &cfg,
            })
            .unwrap();
        assert_eq!(depeg_eval.action, TailRiskAction::ReduceOnly);
        assert!(!depeg_eval.allows_new_entry());
        assert!(
            depeg_eval
                .reasons
                .contains(&"stablecoin_depeg_reduce_only:USDG".to_string())
        );
    }

    #[test]
    fn corporate_action_guard_blocks_entries_when_slow_band_disabled_and_triggers_flatten() {
        let mut cfg = zero_fee_test_config();
        cfg.persist_ms = 0;
        cfg.slow_band_enabled = false;
        cfg.scan_gates_enabled = false;
        cfg.corporate_actions.scheduled_ex_date = Some("2026-12-03".into());
        cfg.corporate_actions.scheduled_announced_at_ms = Some(1_796_169_600_000); // 2026-12-02T00:00:00Z
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        let guard_cfg = cfg
            .corporate_actions
            .build_static_guard(&cfg.arcus_symbol)
            .expect("scheduled corporate action guard");
        let announced_ms = guard_cfg.announced_at_ms as u64;
        let force_flat_ms = guard_cfg.force_flat_at_ms as u64;
        engine.set_corporate_action(Some(guard_cfg));
        let dl = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();

        // After announcement (and before force-flat cutoff), new entries are blocked (reduce-only),
        // even when slow_band_enabled == false.
        let blocked = engine.on_books(
            announced_ms,
            &arc_book(announced_ms, "99.89", "99.90", "5"),
            &xyz_book(announced_ms, &[("100.10", "5")], &[("100.11", "5")]),
            announced_ms,
            &dl,
            true,
        );
        assert_eq!(
            blocked,
            BasisAction::Hold {
                reason: "corporate_action_open_halted"
            }
        );

        // Existing open position can still exit during the reduce-only window.
        engine.reconcile_positions(
            d("1.0"),
            d("-1.0"),
            announced_ms + 10,
            announced_ms + 10,
            announced_ms + 10,
        );
        let exit_act = engine.on_books(
            announced_ms + 20,
            &arc_book(announced_ms + 20, "100.06", "100.07", "5"),
            &xyz_book(announced_ms + 20, &[("99.99", "5")], &[("100.00", "5")]),
            announced_ms + 20,
            &dl,
            true,
        );
        assert!(
            matches!(exit_act, BasisAction::ExitPairIoc { .. }),
            "{exit_act:?}"
        );

        // At force_flat_at_ms, remaining open position triggers HaltAndFlatten.
        let flatten_act = engine.on_books(
            force_flat_ms,
            &arc_book(force_flat_ms, "99.99", "100.00", "5"),
            &xyz_book(force_flat_ms, &[("99.99", "5")], &[("100.00", "5")]),
            force_flat_ms,
            &dl,
            true,
        );
        assert!(matches!(
            flatten_act,
            BasisAction::HaltAndFlatten { ref reason, .. } if reason == "corporate_action_force_flat"
        ));
    }

    #[test]
    fn execution_mode_defaults_to_concurrent_and_accepts_sequential_bounded_and_shared_quota() {
        let base_toml = include_str!("../../config.arcus_xyz_basis.example.toml");
        let parsed: ArcusXyzBasisConfig = toml::from_str(base_toml).unwrap();
        assert_eq!(parsed.execution_mode, BasisExecutionMode::Concurrent);
        assert_eq!(parsed.dms_preset, BasisDmsPreset::HighSafety);
        assert_eq!(parsed.dms_max_daily_fires, DEFAULT_MAX_DAILY_DMS_FIRES);
        assert!(parsed.shared_quota.arcus_ledger_path.is_none());
        assert!(parsed.shared_quota.hl_ledger_path.is_none());

        let seq_toml = format!(
            "execution_mode = \"sequential_bounded\"\ndms_preset = \"budget_saver\"\ndms_max_daily_fires = 5\n{base_toml}\n\n[shared_quota]\narcus_ledger_path = \"state/arcus_quota.bin\"\nhl_ledger_path = \"state/hl_quota.bin\"\ncapacity = 512\n"
        );
        let seq_cfg: ArcusXyzBasisConfig = toml::from_str(&seq_toml).unwrap();
        seq_cfg.validate().unwrap();
        assert_eq!(
            seq_cfg.execution_mode,
            BasisExecutionMode::SequentialBounded
        );
        assert_eq!(seq_cfg.dms_preset, BasisDmsPreset::BudgetSaver);
        assert_eq!(seq_cfg.dms_max_daily_fires, 5);
        assert_eq!(seq_cfg.shared_quota.capacity, Some(512));

        let mut bad_fires = seq_cfg.clone();
        bad_fires.dms_max_daily_fires = 11;
        assert!(bad_fires.validate().is_err());

        let mut bad_cap = seq_cfg;
        bad_cap.shared_quota.capacity = Some(0);
        assert!(bad_cap.validate().is_err());
    }

    #[test]
    fn plan_sequential_leg2_skips_zero_fill_bounds_hedge_and_aborts_on_adverse_move() {
        let mut cfg = test_config();
        cfg.execution_mode = BasisExecutionMode::SequentialBounded;
        cfg.arcus_entry_fee_bps = 1.12;
        cfg.arcus_exit_fee_bps = 1.12;
        cfg.hl_entry_fee_bps = 0.90;
        cfg.hl_exit_fee_bps = 0.90;
        let engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        let leg_plan = engine.select_leg_plan(true);
        assert_eq!(leg_plan.first_leg, BasisVenue::Arcus);
        assert_eq!(leg_plan.hedge_leg, BasisVenue::Hyperliquid);

        let arc = arc_book(10_000, "99.98", "100.00", "5");
        let xyz = xyz_book(10_000, &[("100.20", "5")], &[("100.22", "5")]);

        // 1. Zero Leg 1 fill skips Leg 2 completely.
        assert_eq!(
            plan_sequential_leg2(&cfg, &leg_plan, Decimal::ZERO, d("100.00"), &arc, &xyz, 10),
            SequentialLeg2Decision::SkipHedgeZeroFirstFill
        );

        match plan_sequential_leg2(&cfg, &leg_plan, d("0.75"), d("100.00"), &arc, &xyz, 15) {
            SequentialLeg2Decision::DispatchBoundedHedge {
                hedge_venue,
                hedge_is_buy,
                qty,
                hedge_limit_px,
                projected_net_bps,
            } => {
                assert!(
                    hedge_venue == BasisVenue::Hyperliquid && !hedge_is_buy && qty == d("0.75")
                );
                assert!(hedge_limit_px > d("100.00") && projected_net_bps > 10.0);
            }
            other => panic!("expected DispatchBoundedHedge, got {other:?}"),
        }

        let arc_adv = arc_book(10_050, "99.85", "99.86", "5");
        match plan_sequential_leg2(&cfg, &leg_plan, d("0.75"), d("100.00"), &arc_adv, &xyz, 50) {
            SequentialLeg2Decision::AbortAndFlattenLeg1 {
                flatten_venue,
                flatten_is_buy,
                qty,
                flatten_limit_px,
                adverse_move_bps,
                reason,
                ..
            } => {
                assert!(flatten_venue == BasisVenue::Arcus && !flatten_is_buy && qty == d("0.75"));
                assert!(flatten_limit_px < d("99.85") && adverse_move_bps >= 8.0);
                assert_eq!(reason, "first_leg_adverse_move_exceeded");
            }
            other => panic!("expected AbortAndFlattenLeg1, got {other:?}"),
        }
    }

    #[test]
    fn implementation_shortfall_computes_all_six_perold_kissell_components_and_markouts() {
        let input = ImplementationShortfallInput {
            intent_id: "pair-123".into(),
            execution_mode: BasisExecutionMode::SequentialBounded,
            direction_arcus_buy: true,
            leg1_venue: BasisVenue::Arcus,
            leg2_venue: BasisVenue::Hyperliquid,
            leg1_is_buy: true,
            target_qty: d("2.0"),
            leg1_signal_px: d("100.00"),
            leg2_signal_px: d("100.20"),
            leg1_arrival_px: d("100.02"), // +2 bp arrival cost on leg1
            leg2_arrival_px: d("100.19"), // +1 bp arrival cost on leg2
            leg1_filled_qty: d("2.0"),
            leg1_fill_px: Some(d("100.03")), // +1 bp leg1 slip
            leg2_filled_qty: d("1.5"),
            leg2_fill_px: Some(d("100.17")), // +2 bp * 0.75 = +1.5 bp leg2 slip
            orphan_unwind_qty: d("0.5"),
            orphan_unwind_px: Some(d("99.93")), // 0.5 * (100.03 - 99.93) = $0.05 on $200 = +2.5 bp
            leg1_fee_rate: 0.000112,
            leg2_fee_rate: 0.000090,
            orphan_unwind_fee_rate: 0.000112,
            funding_net_usd: -0.02, // -1 bp funding credit
            signal_ts_ms: 1_000,
            arrival_ts_ms: 1_005,
            recorded_ms: 1_020,
        };
        let mut rec = ImplementationShortfallRecord::compute(&input);
        assert_eq!(rec.components.len(), 6);
        let kinds = [
            IsComponentKind::SignalToArrival,
            IsComponentKind::Leg1Slip,
            IsComponentKind::Leg2HedgeSlip,
            IsComponentKind::OrphanUnwindCost,
            IsComponentKind::ExplicitFees,
            IsComponentKind::FundingNet,
        ];
        for (idx, kind) in kinds.into_iter().enumerate() {
            assert_eq!(rec.components[idx].kind, kind);
        }
        assert!(
            (rec.signal_to_arrival_bps - 3.0).abs() < 1e-6
                && (rec.leg1_slip_bps - 1.0).abs() < 1e-6
        );
        assert!(
            (rec.leg2_hedge_slip_bps - 1.5).abs() < 1e-6
                && (rec.orphan_unwind_cost_bps - 2.5).abs() < 1e-6
        );
        assert!(rec.explicit_fees_bps > 2.0 && (rec.funding_net_bps + 1.0).abs() < 1e-6);
        let (sb, su) = rec
            .components
            .iter()
            .fold((0.0, 0.0), |(a, b), c| (a + c.bps, b + c.usd));
        assert!(
            (rec.total_shortfall_bps - sb).abs() < 1e-9
                && (rec.total_shortfall_usd - su).abs() < 1e-9
        );
        let m100 = rec
            .record_markout(
                100,
                true,
                input.leg1_fill_px,
                input.leg2_fill_px,
                d("100.08"),
                d("100.12"),
            )
            .unwrap();
        assert!(
            m100 > 9.0 && rec.markout_100ms_bps == Some(m100) && rec.markout_500ms_bps.is_none()
        );
    }

    #[test]
    fn basis_journal_unpaired_session_start_blocks_restart_and_allocates_unique_arcus_cids() {
        let dir = std::env::temp_dir().join(format!("aleph-basis-w2j-{}", uuid::Uuid::new_v4()));
        let path = dir.join("journal.ndjson");
        let j1 = BasisJournal::open_and_check_restart(path.clone()).unwrap();
        assert!(j1.session_epoch() == 1 && j1.next_arcus_client_order_id().is_err());
        let start = BasisJournalEvent::SessionStart {
            network: "testnet".into(),
            arcus_symbol: "ANT-USD".into(),
            hl_coin: "xyz:ANT".into(),
            dry_run: true,
            journal_ms: 1_000,
        };
        j1.append(&start).unwrap();
        let cid1 = j1.next_arcus_client_order_id().unwrap();
        let cid2 = j1.next_arcus_client_order_id().unwrap();
        assert!(cid1 != cid2 && cid1.as_str().starts_with("a-0001-") && cid1.as_str().len() == 19);
        assert!(BasisJournal::check_clean_restart(&path).is_err());
        drop(j1);
        assert!(BasisJournal::open_and_check_restart(path.clone()).is_err());
        let rec_ev = ReconciledRecovery {
            recovered_epoch: 1,
            resolved_client_ids: vec![],
            venues: vec!["arcus".into(), "hyperliquid".into()],
            evidence: "flat and no open orders".into(),
        };
        BasisJournal::record_reconciled_recovery(&path, &rec_ev, JournalNs(2_000_000_000)).unwrap();
        assert_eq!(
            BasisJournal::open_and_check_restart(path)
                .unwrap()
                .session_epoch(),
            2
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
