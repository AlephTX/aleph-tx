//! Pure, zero-allocation hot-path strategy engine and deterministic P0 replay
//! for **Method 2 (`Arcus Passive PostOnly Maker x Lighter-RH IOC Taker Hedge`)**.
//!
//! Strictly decoupled from exchange clients: ZERO `use crate::exchanges::*` imports.
//! All risk reservations, monotonic clock checks, `on_passive_fill` precedence over
//! cancel-in-flight, non-zero `hedge_delay_ms`, bounded orphan retries, USDG/USDC
//! divergence halts, daily loss caps, and realized `$/M` cost circuit breakers live
//! here so offline unit tests, deterministic P0 replay, read-only shadow, and live
//! canary share one verified state machine.

use crate::execution::{
    ExecutionJournalRecord, JournalNs, LatencyTrace, OmsCreateRequest, OmsError, OmsFill, OmsOrder,
    OmsOrderIdRef, OmsOrderState, OmsRejectedRequest, OmsSide, OmsTimeInForce,
    TurnoverPositionAudit, TurnoverSessionContext, UnifiedOms, VenueId, VenueMarketId,
};
mod inputs;
pub mod spread_floor;
use crate::transport::RejectEffect;
use anyhow::{Context, Result, bail, ensure};
pub use inputs::{MakerPlaceSubmit, TurnoverIntentOpenInput, TurnoverIntentTerminalInput};
use inputs::{
    default_arcus_exchange_id, default_arcus_symbol, default_inventory_skew_bps,
    default_lighter_domain, default_lighter_rh_exchange_id, default_lighter_rh_market_id,
    default_lot_size, default_max_improve_ticks, default_min_notional_usd, default_min_order_size,
    default_network, default_requote_threshold_ticks, default_symbol, default_symbol_id,
    default_tick_size, default_true, should_requote_active_slot, validate_network_and_domain,
    validate_static_precision,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
pub use spread_floor::{
    ImmediateHedgePricingConfig, carry_early_profit_exit_ready, compute_target_quotes_for_cfg,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Replay-only pre-send hedge latency default (modeling Lighter-RH `300 ms` speed bump + RTT).
/// Live/canary execution uses [`DEFAULT_LIVE_HEDGE_DISPATCH_DELAY_MS`] (`0 ms`) by default.
pub const DEFAULT_HEDGE_DELAY_MS: u64 = 330;
pub const DEFAULT_REPLAY_HEDGE_DELAY_MS: u64 = DEFAULT_HEDGE_DELAY_MS;
pub const DEFAULT_LIVE_HEDGE_DISPATCH_DELAY_MS: u64 = 0;
pub const MAX_PENDING_HEDGES: usize = 32;
pub const MAX_LOTS_FIFO: usize = 64;

fn default_clip_usd() -> f64 {
    100.0
}
fn default_max_inventory_usd() -> f64 {
    200.0
}
fn default_allocated_capital_usd() -> f64 {
    500.0
}
fn default_daily_loss_limit_pct() -> f64 {
    0.05
}
fn default_max_daily_loss_usd() -> f64 {
    25.0
}
fn default_arcus_taker_fee_bps() -> f64 {
    2.1375
}
fn default_fx_drag_bps() -> f64 {
    1.0
}
fn default_lead_beta() -> f64 {
    0.50
}
fn default_microprice_alpha_weight() -> f64 {
    0.25
}
fn default_basis_ewma_tau_ms() -> f64 {
    120_000.0
}
fn default_lead_ewma_tau_ms() -> f64 {
    1_500.0
}
fn default_max_lead_shift_bps() -> f64 {
    5.0
}
fn default_hedge_delay_ms() -> u64 {
    DEFAULT_HEDGE_DELAY_MS
}
fn default_rh_speedbump_ms() -> u64 {
    300
}
fn default_cost_breaker_eval_interval_ms() -> u64 {
    60_000
}
fn default_max_cost_breaker_stale_ms() -> u64 {
    180_000
}
fn default_submit_rtt_ms() -> u64 {
    50
}
fn default_cancel_rtt_ms() -> u64 {
    50
}
fn default_hedge_slippage_bps() -> f64 {
    5.0
}
fn default_max_book_age_ms() -> u64 {
    2_000
}
fn default_max_venue_clock_skew_ms() -> u64 {
    2_000
}
fn default_poll_interval_ms() -> u64 {
    100
}
fn default_max_consecutive_hedge_failures() -> u32 {
    3
}
fn default_max_orphan_retries() -> u32 {
    3
}
fn default_max_orphan_notional_usd() -> f64 {
    150.0
}
fn default_max_usdg_usdc_divergence_bps() -> f64 {
    30.0
}
fn default_max_peg_age_ms() -> u64 {
    60_000
}
fn default_max_cost_per_million_usd() -> f64 {
    5.0
}
fn default_min_cost_breaker_volume_usd() -> f64 {
    1_000.0
}
fn default_max_l1_depth_fraction() -> f64 {
    0.50
}
fn default_queue_ahead_fraction() -> f64 {
    0.50
}
fn default_bbo_shm_path() -> String {
    "/dev/shm/aleph-matrix".to_owned()
}
fn default_journal_path() -> PathBuf {
    PathBuf::from("state/arcus_rh_turnover_journal.ndjson")
}
fn default_daily_loss_state_path() -> PathBuf {
    PathBuf::from("state/arcus_rh_turnover_daily_loss.json")
}
fn default_cancel_lease_lifetime_secs() -> u64 {
    30
}
fn default_cancel_lease_refresh_after_secs() -> u64 {
    10
}
fn default_cancel_lease_stop_before_expiry_secs() -> u64 {
    8
}
fn default_carry_min_hold_ms() -> u64 {
    4 * 3_600_000
}
fn default_carry_max_hold_ms() -> u64 {
    24 * 3_600_000
}
fn default_carry_max_spread_ticks() -> u32 {
    1
}
fn default_carry_quiet_book_ms() -> u64 {
    300
}

/// Configuration for the `4-24h` funding-carry subsidized low-frequency rotation prototype.
/// Default `enabled = false` to preserve existing high-frequency Method 2 baseline behavior.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CarryRotationConfig {
    pub enabled: bool,
    /// Minimum holding duration before rotation unwind (`ms`, default `4h = 14_400_000`).
    #[serde(default = "default_carry_min_hold_ms")]
    pub min_hold_ms: u64,
    /// Hard maximum holding duration forcing rotation unwind (`ms`, default `24h = 86_400_000`).
    #[serde(default = "default_carry_max_hold_ms")]
    pub max_hold_ms: u64,
    /// Maximum allowed L1 spread in ticks on Arcus and RH (`default 1`).
    #[serde(default = "default_carry_max_spread_ticks")]
    pub max_spread_ticks: u32,
    /// Quiet-book gate: minimum milliseconds since last Arcus or RH BBO price change (`default 300`).
    #[serde(default = "default_carry_quiet_book_ms")]
    pub quiet_book_ms: u64,
    /// Minimum projected net funding carry over `min_hold_ms` (`bps`, default `0.0`).
    #[serde(default)]
    pub min_net_carry_bps: f64,
    /// Alternate opening direction (`Buy -> Sell -> Buy`) across completed rotation cycles (`default true`).
    #[serde(default = "default_true")]
    pub alternate_sides: bool,
}

impl Default for CarryRotationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_hold_ms: default_carry_min_hold_ms(),
            max_hold_ms: default_carry_max_hold_ms(),
            max_spread_ticks: default_carry_max_spread_ticks(),
            quiet_book_ms: default_carry_quiet_book_ms(),
            min_net_carry_bps: 0.0,
            alternate_sides: true,
        }
    }
}

impl CarryRotationConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.min_hold_ms > 0 && self.max_hold_ms >= self.min_hold_ms,
            "carry_rotation requires 0 < min_hold_ms <= max_hold_ms"
        );
        ensure!(
            self.max_spread_ticks > 0,
            "carry_rotation.max_spread_ticks must be > 0"
        );
        ensure!(
            self.min_net_carry_bps.is_finite(),
            "carry_rotation.min_net_carry_bps must be finite"
        );
        Ok(())
    }
}

/// Configuration for Method 2 (`Arcus Passive PostOnly Maker x Lighter-RH Taker Hedge`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArcusRhTurnoverConfig {
    #[serde(default = "default_network")]
    pub network: String,
    /// Target Lighter hedge domain: `"robinhood"` (chain 466324, USDG) or `"core"` (chain 304, USDC).
    #[serde(default = "default_lighter_domain")]
    pub lighter_domain: String,
    #[serde(default = "default_symbol")]
    pub symbol: String,
    #[serde(default = "default_arcus_symbol")]
    pub arcus_symbol: String,
    #[serde(default = "default_lighter_rh_market_id")]
    pub lighter_rh_market_id: i64,
    #[serde(default = "default_symbol_id")]
    pub symbol_id: u16,
    #[serde(default = "default_arcus_exchange_id")]
    pub arcus_exchange_id: u8,
    #[serde(default = "default_lighter_rh_exchange_id")]
    pub lighter_rh_exchange_id: u8,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub live_enabled: bool,
    #[serde(default = "default_true")]
    pub require_arcus_cancel_lease: bool,
    #[serde(default = "default_cancel_lease_lifetime_secs")]
    pub cancel_lease_lifetime_secs: u64,
    #[serde(default = "default_cancel_lease_refresh_after_secs")]
    pub cancel_lease_refresh_after_secs: u64,
    #[serde(default = "default_cancel_lease_stop_before_expiry_secs")]
    pub cancel_lease_stop_before_expiry_secs: u64,
    #[serde(default = "default_tick_size")]
    pub tick_size: f64,
    #[serde(default = "default_lot_size")]
    pub lot_size: f64,
    #[serde(default = "default_min_order_size")]
    pub min_order_size: f64,
    #[serde(default = "default_min_notional_usd")]
    pub min_notional_usd: f64,
    #[serde(default = "default_clip_usd")]
    pub clip_usd: f64,
    #[serde(default = "default_max_inventory_usd")]
    pub max_inventory_usd: f64,
    #[serde(default = "default_allocated_capital_usd")]
    pub allocated_capital_usd: f64,
    #[serde(default = "default_daily_loss_limit_pct")]
    pub daily_loss_limit_pct: f64,
    #[serde(default = "default_max_daily_loss_usd")]
    pub max_daily_loss_usd: f64,
    #[serde(default)]
    pub arcus_maker_fee_bps: f64,
    #[serde(default = "default_arcus_taker_fee_bps")]
    pub arcus_taker_fee_bps: f64,
    #[serde(default)]
    pub rh_taker_fee_bps: f64,
    #[serde(default = "default_fx_drag_bps")]
    pub fx_drag_bps: f64,
    /// Minimum net entry edge in bps (may be `<= 0.0` in zero-points turnover mode).
    #[serde(default)]
    pub entry_edge_bps: f64,
    #[serde(default = "default_lead_beta")]
    pub lead_beta: f64,
    #[serde(default = "default_microprice_alpha_weight")]
    pub microprice_alpha_weight: f64,
    #[serde(default = "default_basis_ewma_tau_ms")]
    pub basis_ewma_tau_ms: f64,
    #[serde(default = "default_lead_ewma_tau_ms")]
    pub lead_ewma_tau_ms: f64,
    #[serde(default = "default_max_lead_shift_bps")]
    pub max_lead_shift_bps: f64,
    #[serde(default = "default_inventory_skew_bps")]
    pub inventory_skew_bps: f64,
    #[serde(default = "default_max_improve_ticks")]
    pub max_improve_ticks: u32,
    #[serde(default = "default_requote_threshold_ticks")]
    pub requote_threshold_ticks: u32,
    /// Optional tighter requote tolerance (ticks) for adverse drift only; `None` keeps symmetric behavior.
    #[serde(default)]
    pub adverse_requote_threshold_ticks: Option<u32>,
    /// Mandatory non-zero Lighter-RH taker hedge latency (330 ms default; 0 rejected by `--check`).
    /// Used for offline deterministic replay when `replay_hedge_delay_ms` is unset.
    #[serde(default = "default_hedge_delay_ms")]
    pub hedge_delay_ms: u64,
    /// Pre-send Lighter-RH IOC hedge dispatch delay in live/canary execution (`0 ms` default,
    /// avoiding stacking a local `330 ms` wait on top of Lighter-RH's `300 ms` taker speed bump).
    #[serde(default)]
    pub live_hedge_dispatch_delay_ms: u64,
    /// Optional explicit replay hedge latency (`ms`); when `None`, falls back to
    /// `hedge_delay_ms` (`330 ms` default) so existing replay tapes keep 100% parity.
    #[serde(default)]
    pub replay_hedge_delay_ms: Option<u64>,
    /// Lighter-RH venue taker speed-bump already enforced by the exchange (`300 ms` default).
    #[serde(default = "default_rh_speedbump_ms")]
    pub rh_speedbump_ms: u64,
    #[serde(default = "default_submit_rtt_ms")]
    pub submit_rtt_ms: u64,
    #[serde(default = "default_cancel_rtt_ms")]
    pub cancel_rtt_ms: u64,
    #[serde(default = "default_hedge_slippage_bps")]
    pub hedge_slippage_bps: f64,
    #[serde(default = "default_max_book_age_ms")]
    pub max_book_age_ms: u64,
    #[serde(default = "default_max_venue_clock_skew_ms")]
    pub max_venue_clock_skew_ms: u64,
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_max_consecutive_hedge_failures")]
    pub max_consecutive_hedge_failures: u32,
    #[serde(default = "default_max_orphan_retries")]
    pub max_orphan_retries: u32,
    #[serde(default = "default_max_orphan_notional_usd")]
    pub max_orphan_notional_usd: f64,
    /// Halt when `|arc_confirmed_pos + rh_confirmed_pos|` (Arcus fills not yet offset on
    /// Lighter-RH, including queued hedges and the sub-lot hedge residual) is worth more than
    /// this many USD at the reference mid. `None` uses `max_orphan_notional_usd`, which already
    /// bounds the queued-hedge notional, so in a self-consistent engine this limit trips no
    /// earlier than the orphan breaker; it catches position resets from venue reconciliation.
    #[serde(default)]
    pub max_net_unhedged_usd: Option<f64>,
    #[serde(default = "default_max_usdg_usdc_divergence_bps")]
    pub max_usdg_usdc_divergence_bps: f64,
    #[serde(default = "default_max_peg_age_ms")]
    pub max_peg_age_ms: u64,
    #[serde(default)]
    pub require_fresh_usdg_usdc_peg: bool,
    #[serde(default = "default_max_cost_per_million_usd")]
    pub max_cost_per_million_usd: f64,
    #[serde(default = "default_min_cost_breaker_volume_usd")]
    pub min_cost_breaker_volume_usd: f64,
    /// Cadence (`ms`, default `60_000`) for recalculating `$/M` from real reconciled exchange fills.
    #[serde(default = "default_cost_breaker_eval_interval_ms")]
    pub cost_breaker_eval_interval_ms: u64,
    /// Longest gap (`ms`, default `180_000`) allowed between completed reconciled `$/M`
    /// evaluations. Deferrals for a pending hedge or a short IP budget do not reset it; past
    /// this gap the live canary halts with `CostBreakerStale` instead of trading unmeasured.
    #[serde(default = "default_max_cost_breaker_stale_ms")]
    pub max_cost_breaker_stale_ms: u64,
    /// When `true` (enabled in live canary), `CostPerMillionBreached` triggers exclusively on
    /// real reconciled exchange fill checkpoints rather than configured-rate running estimates.
    #[serde(default)]
    pub use_reconciled_cost_breaker: bool,
    /// Optional `4-24h` funding-carry subsidized low-frequency rotation prototype.
    #[serde(default)]
    pub carry_rotation: CarryRotationConfig,
    #[serde(default)]
    pub immediate_hedge_pricing: ImmediateHedgePricingConfig,
    #[serde(default = "default_max_l1_depth_fraction")]
    pub max_l1_depth_fraction: f64,
    #[serde(default = "default_queue_ahead_fraction")]
    pub queue_ahead_fraction: f64,
    #[serde(default)]
    pub declared_end_ms: Option<u64>,
    #[serde(default)]
    pub terminal_drain_ms: Option<u64>,
    #[serde(default)]
    pub warmup_ms: u64,
    #[serde(default)]
    pub shm_enabled: bool,
    #[serde(default = "default_true")]
    pub private_ws_enabled: bool,
    #[serde(default)]
    pub lighter_static_precision:
        Option<crate::exchanges::lighter::rest_guard::LighterMarketPrecision>,
    #[serde(default = "default_true")]
    pub ws_first_execution: bool,
    #[serde(default = "default_bbo_shm_path")]
    pub bbo_shm_path: String,
    #[serde(default = "default_journal_path")]
    pub journal_path: PathBuf,
    #[serde(default = "default_daily_loss_state_path")]
    pub daily_loss_state_path: PathBuf,
    /// Optional directory for cross-process [`crate::order_budget::SharedQuotaBacking`] ledgers
    /// (`lighter_rest.qta`, `lighter_create.qta`, `lighter_cancel.qta`, `lighter_modify.qta`).
    #[serde(default)]
    pub rh_shared_quota_dir: Option<PathBuf>,
    /// Forbidden EVM L1 addresses (e.g. Track 2's L1 address) that Track 3 must never share.
    #[serde(default)]
    pub forbidden_shared_l1_addresses: Vec<String>,
}

impl Default for ArcusRhTurnoverConfig {
    fn default() -> Self {
        Self {
            network: default_network(),
            lighter_domain: default_lighter_domain(),
            symbol: default_symbol(),
            arcus_symbol: default_arcus_symbol(),
            lighter_rh_market_id: default_lighter_rh_market_id(),
            symbol_id: default_symbol_id(),
            arcus_exchange_id: default_arcus_exchange_id(),
            lighter_rh_exchange_id: default_lighter_rh_exchange_id(),
            dry_run: true,
            live_enabled: false,
            require_arcus_cancel_lease: true,
            cancel_lease_lifetime_secs: default_cancel_lease_lifetime_secs(),
            cancel_lease_refresh_after_secs: default_cancel_lease_refresh_after_secs(),
            cancel_lease_stop_before_expiry_secs: default_cancel_lease_stop_before_expiry_secs(),
            tick_size: default_tick_size(),
            lot_size: default_lot_size(),
            min_order_size: default_min_order_size(),
            min_notional_usd: default_min_notional_usd(),
            clip_usd: default_clip_usd(),
            max_inventory_usd: default_max_inventory_usd(),
            allocated_capital_usd: default_allocated_capital_usd(),
            daily_loss_limit_pct: default_daily_loss_limit_pct(),
            max_daily_loss_usd: default_max_daily_loss_usd(),
            arcus_maker_fee_bps: 0.0,
            arcus_taker_fee_bps: default_arcus_taker_fee_bps(),
            rh_taker_fee_bps: 0.0,
            fx_drag_bps: default_fx_drag_bps(),
            entry_edge_bps: 0.0,
            lead_beta: default_lead_beta(),
            microprice_alpha_weight: default_microprice_alpha_weight(),
            basis_ewma_tau_ms: default_basis_ewma_tau_ms(),
            lead_ewma_tau_ms: default_lead_ewma_tau_ms(),
            max_lead_shift_bps: default_max_lead_shift_bps(),
            inventory_skew_bps: default_inventory_skew_bps(),
            max_improve_ticks: default_max_improve_ticks(),
            requote_threshold_ticks: default_requote_threshold_ticks(),
            adverse_requote_threshold_ticks: None,
            hedge_delay_ms: default_hedge_delay_ms(),
            live_hedge_dispatch_delay_ms: DEFAULT_LIVE_HEDGE_DISPATCH_DELAY_MS,
            replay_hedge_delay_ms: None,
            rh_speedbump_ms: default_rh_speedbump_ms(),
            submit_rtt_ms: default_submit_rtt_ms(),
            cancel_rtt_ms: default_cancel_rtt_ms(),
            hedge_slippage_bps: default_hedge_slippage_bps(),
            max_book_age_ms: default_max_book_age_ms(),
            max_venue_clock_skew_ms: default_max_venue_clock_skew_ms(),
            poll_interval_ms: default_poll_interval_ms(),
            max_consecutive_hedge_failures: default_max_consecutive_hedge_failures(),
            max_orphan_retries: default_max_orphan_retries(),
            max_orphan_notional_usd: default_max_orphan_notional_usd(),
            max_net_unhedged_usd: None,
            max_usdg_usdc_divergence_bps: default_max_usdg_usdc_divergence_bps(),
            max_peg_age_ms: default_max_peg_age_ms(),
            require_fresh_usdg_usdc_peg: false,
            max_cost_per_million_usd: default_max_cost_per_million_usd(),
            min_cost_breaker_volume_usd: default_min_cost_breaker_volume_usd(),
            cost_breaker_eval_interval_ms: default_cost_breaker_eval_interval_ms(),
            max_cost_breaker_stale_ms: default_max_cost_breaker_stale_ms(),
            use_reconciled_cost_breaker: false,
            carry_rotation: CarryRotationConfig::default(),
            immediate_hedge_pricing: ImmediateHedgePricingConfig::default(),
            max_l1_depth_fraction: default_max_l1_depth_fraction(),
            queue_ahead_fraction: default_queue_ahead_fraction(),
            declared_end_ms: None,
            terminal_drain_ms: None,
            warmup_ms: 0,
            shm_enabled: false,
            private_ws_enabled: true,
            lighter_static_precision: None,
            ws_first_execution: true,
            bbo_shm_path: default_bbo_shm_path(),
            journal_path: default_journal_path(),
            daily_loss_state_path: default_daily_loss_state_path(),
            rh_shared_quota_dir: None,
            forbidden_shared_l1_addresses: Vec::new(),
        }
    }
}

impl ArcusRhTurnoverConfig {
    /// Effective offline replay hedge latency (`ms`), using `replay_hedge_delay_ms` if set or
    /// `hedge_delay_ms` (`330 ms` default) otherwise.
    #[inline]
    pub fn effective_replay_hedge_delay_ms(&self) -> u64 {
        self.replay_hedge_delay_ms.unwrap_or(self.hedge_delay_ms)
    }

    /// Validate offline config invariants (rejects `hedge_delay_ms == 0`, bad tick/lot, missing budgets).
    pub fn validate(&self) -> Result<()> {
        validate_network_and_domain(&self.network, &self.lighter_domain)?;
        validate_static_precision(self.lighter_static_precision.as_ref(), &self.symbol)?;
        ensure!(!self.symbol.trim().is_empty(), "symbol must be non-empty");
        ensure!(
            !self.arcus_symbol.trim().is_empty(),
            "arcus_symbol must be non-empty"
        );
        ensure!(
            self.lighter_rh_market_id >= 0 && self.lighter_rh_market_id != 255,
            "lighter_rh_market_id ({}) invalid",
            self.lighter_rh_market_id
        );
        ensure!(
            self.symbol_id > 0 && self.symbol_id < 2048,
            "symbol_id ({}) must be in 1..2048",
            self.symbol_id
        );
        ensure!(
            self.arcus_exchange_id != self.lighter_rh_exchange_id,
            "arcus_exchange_id and lighter_rh_exchange_id must differ"
        );
        ensure!(
            self.hedge_delay_ms > 0 && self.effective_replay_hedge_delay_ms() > 0,
            "hedge_delay_ms and replay_hedge_delay_ms must be > 0 (0 ms instantaneous replay hedge is forbidden; default 330 ms)"
        );
        ensure!(
            self.tick_size.is_finite() && self.tick_size > 0.0,
            "tick_size must be finite and > 0"
        );
        ensure!(
            self.lot_size.is_finite() && self.lot_size > 0.0,
            "lot_size must be finite and > 0"
        );
        ensure!(
            self.min_order_size.is_finite() && self.min_order_size >= self.lot_size - 1e-12,
            "min_order_size must be finite and >= lot_size"
        );
        ensure!(
            self.min_notional_usd.is_finite() && self.min_notional_usd >= 0.0,
            "min_notional_usd must be finite and >= 0"
        );
        ensure!(
            self.clip_usd.is_finite()
                && self.clip_usd > 0.0
                && self.clip_usd >= self.min_notional_usd,
            "clip_usd must be finite, > 0, and >= min_notional_usd"
        );
        ensure!(
            self.max_inventory_usd.is_finite() && self.max_inventory_usd >= self.clip_usd,
            "max_inventory_usd must be finite and >= clip_usd"
        );
        ensure!(
            self.allocated_capital_usd.is_finite() && self.allocated_capital_usd > 0.0,
            "allocated_capital_usd must be finite and > 0"
        );
        ensure!(
            self.daily_loss_limit_pct.is_finite()
                && self.daily_loss_limit_pct > 0.0
                && self.daily_loss_limit_pct < 1.0,
            "daily_loss_limit_pct must be finite and in (0, 1)"
        );
        ensure!(
            self.max_daily_loss_usd.is_finite()
                && self.max_daily_loss_usd > 0.0
                && self.max_daily_loss_usd
                    <= self.allocated_capital_usd * self.daily_loss_limit_pct + 1e-9,
            "max_daily_loss_usd must be > 0 and <= allocated_capital_usd * daily_loss_limit_pct"
        );
        ensure!(
            self.arcus_maker_fee_bps.is_finite() && self.arcus_maker_fee_bps >= -5.0,
            "arcus_maker_fee_bps invalid"
        );
        ensure!(
            self.arcus_taker_fee_bps.is_finite() && self.arcus_taker_fee_bps >= 0.0,
            "arcus_taker_fee_bps must be >= 0"
        );
        ensure!(
            self.rh_taker_fee_bps.is_finite() && self.rh_taker_fee_bps >= 0.0,
            "rh_taker_fee_bps must be >= 0"
        );
        ensure!(
            self.fx_drag_bps.is_finite() && self.fx_drag_bps >= 0.0,
            "fx_drag_bps must be >= 0"
        );
        ensure!(
            self.entry_edge_bps.is_finite() && (-50.0..=500.0).contains(&self.entry_edge_bps),
            "entry_edge_bps must be finite and in [-50, 500]"
        );
        ensure!(
            self.lead_beta.is_finite() && (0.0..=2.0).contains(&self.lead_beta),
            "lead_beta must be in [0, 2]"
        );
        ensure!(
            self.microprice_alpha_weight.is_finite()
                && (0.0..=1.0).contains(&self.microprice_alpha_weight),
            "microprice_alpha_weight must be in [0, 1]"
        );
        ensure!(
            self.basis_ewma_tau_ms.is_finite() && self.basis_ewma_tau_ms > 0.0,
            "basis_ewma_tau_ms must be > 0"
        );
        ensure!(
            self.lead_ewma_tau_ms.is_finite() && self.lead_ewma_tau_ms > 0.0,
            "lead_ewma_tau_ms must be > 0"
        );
        ensure!(
            self.max_lead_shift_bps.is_finite() && self.max_lead_shift_bps >= 0.0,
            "max_lead_shift_bps must be >= 0"
        );
        ensure!(
            self.inventory_skew_bps.is_finite() && self.inventory_skew_bps >= 0.0,
            "inventory_skew_bps must be >= 0"
        );
        ensure!(
            self.hedge_slippage_bps.is_finite() && (0.0..=100.0).contains(&self.hedge_slippage_bps),
            "hedge_slippage_bps must be in [0, 100]"
        );
        ensure!(self.max_book_age_ms > 0, "max_book_age_ms must be > 0");
        ensure!(self.poll_interval_ms > 0, "poll_interval_ms must be > 0");
        ensure!(
            self.max_consecutive_hedge_failures > 0,
            "max_consecutive_hedge_failures must be > 0"
        );
        ensure!(
            self.max_orphan_retries > 0,
            "max_orphan_retries must be > 0"
        );
        ensure!(
            self.max_orphan_notional_usd.is_finite() && self.max_orphan_notional_usd > 0.0,
            "max_orphan_notional_usd must be > 0"
        );
        if let Some(limit) = self.max_net_unhedged_usd {
            ensure!(
                limit.is_finite() && limit > 0.0 && limit <= self.max_inventory_usd,
                "max_net_unhedged_usd ({limit}) must be finite, > 0, and <= max_inventory_usd"
            );
        }
        ensure!(
            self.max_usdg_usdc_divergence_bps.is_finite()
                && self.max_usdg_usdc_divergence_bps > 0.0,
            "max_usdg_usdc_divergence_bps must be > 0"
        );
        ensure!(self.max_peg_age_ms > 0, "max_peg_age_ms must be > 0");
        ensure!(
            self.max_cost_per_million_usd.is_finite() && self.max_cost_per_million_usd > 0.0,
            "max_cost_per_million_usd must be > 0"
        );
        ensure!(
            self.min_cost_breaker_volume_usd.is_finite() && self.min_cost_breaker_volume_usd >= 0.0,
            "min_cost_breaker_volume_usd must be >= 0"
        );
        ensure!(
            self.cost_breaker_eval_interval_ms > 0,
            "cost_breaker_eval_interval_ms must be > 0"
        );
        ensure!(
            self.max_cost_breaker_stale_ms >= self.cost_breaker_eval_interval_ms,
            "max_cost_breaker_stale_ms must be >= cost_breaker_eval_interval_ms"
        );
        self.carry_rotation.validate()?;
        self.immediate_hedge_pricing.validate()?;
        ensure!(
            self.max_l1_depth_fraction.is_finite()
                && self.max_l1_depth_fraction > 0.0
                && self.max_l1_depth_fraction <= 1.0,
            "max_l1_depth_fraction must be in (0, 1]"
        );
        ensure!(
            self.queue_ahead_fraction.is_finite()
                && (0.0..=1.0).contains(&self.queue_ahead_fraction),
            "queue_ahead_fraction must be in [0, 1]"
        );
        ensure!(
            !self.journal_path.as_os_str().is_empty()
                && !self.daily_loss_state_path.as_os_str().is_empty(),
            "journal_path and daily_loss_state_path must be non-empty"
        );
        ensure!(
            self.cancel_lease_lifetime_secs > 5 && self.cancel_lease_lifetime_secs <= 300,
            "cancel_lease_lifetime_secs ({}) must be in 6..=300",
            self.cancel_lease_lifetime_secs
        );
        ensure!(
            self.cancel_lease_refresh_after_secs > 0
                && self.cancel_lease_stop_before_expiry_secs >= 2
                && self
                    .cancel_lease_refresh_after_secs
                    .checked_add(self.cancel_lease_stop_before_expiry_secs)
                    .is_some_and(|sum| sum < self.cancel_lease_lifetime_secs),
            "invalid cancel_lease policy ({}/{}/{}): require refresh > 0, stop_before >= 2, refresh + stop_before < lifetime",
            self.cancel_lease_lifetime_secs,
            self.cancel_lease_refresh_after_secs,
            self.cancel_lease_stop_before_expiry_secs
        );
        if self.live_enabled {
            ensure!(
                !self.dry_run,
                "unsafe config: live_enabled = true cannot be paired with dry_run = true"
            );
            ensure!(
                self.require_arcus_cancel_lease,
                "unsafe live config: require_arcus_cancel_lease must be true"
            );
        }
        Ok(())
    }

    /// Net unhedged USD limit in force: `max_net_unhedged_usd`, else `max_orphan_notional_usd`.
    pub fn effective_max_net_unhedged_usd(&self) -> f64 {
        self.max_net_unhedged_usd
            .unwrap_or(self.max_orphan_notional_usd)
    }

    /// Enforce mandatory dual-leg SHM BBO for `--check`, `--shadow`, `--canary-preflight`, and `--canary`.
    pub fn validate_shm_required(&self) -> Result<()> {
        self.validate()?;
        ensure!(
            self.shm_enabled,
            "shm_enabled must be true for check/shadow/live modes (silent REST BBO fallback is forbidden)"
        );
        ensure!(
            !self.bbo_shm_path.trim().is_empty(),
            "bbo_shm_path must be non-empty when shm_enabled = true"
        );
        Ok(())
    }

    /// Fail-closed gate for `--canary`: refuses unless `dry_run == false`, `live_enabled == true`,
    /// and `shm_enabled == true`.
    pub fn validate_live_canary(&self, confirm_live_canary: bool) -> Result<()> {
        self.validate_shm_required()?;
        ensure!(
            confirm_live_canary,
            "live canary refused: missing --confirm-live-canary"
        );
        ensure!(
            !self.dry_run,
            "live canary refused: config has dry_run = true (fail-closed)"
        );
        ensure!(
            self.live_enabled,
            "live canary refused: config has live_enabled = false (fail-closed)"
        );
        ensure!(
            self.require_arcus_cancel_lease,
            "live canary refused: require_arcus_cancel_lease must be true"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderSide {
    Buy,
    Sell,
}

impl OrderSide {
    #[inline]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }

    #[inline]
    pub const fn sign(self) -> f64 {
        match self {
            Self::Buy => 1.0,
            Self::Sell => -1.0,
        }
    }

    #[inline]
    const fn idx(self) -> usize {
        match self {
            Self::Buy => 0,
            Self::Sell => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaltReason {
    ClockRegression,
    ConsecutiveHedgeFailures,
    OrphanRetriesExhausted,
    ExcessOrphanNotional,
    UsdgUsdcDivergence,
    DailyLossLimit,
    CostPerMillionBreached,
    ExternalHalt,
    /// No reconciled `$/M` evaluation completed within `max_cost_breaker_stale_ms`.
    CostBreakerStale,
    /// `|arc_confirmed_pos + rh_confirmed_pos|` exceeded `effective_max_net_unhedged_usd`.
    NetUnhedgedLimit,
}

impl HaltReason {
    /// Budget and exposure breakers, after which dispatching queued hedges only reduces risk.
    #[inline]
    pub fn permits_hedge_drain(self) -> bool {
        matches!(
            self,
            Self::CostBreakerStale
                | Self::DailyLossLimit
                | Self::CostPerMillionBreached
                | Self::NetUnhedgedLimit
                | Self::ExcessOrphanNotional
                | Self::UsdgUsdcDivergence
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VenueBook {
    pub bid_px: f64,
    pub ask_px: f64,
    pub bid_sz: f64,
    pub ask_sz: f64,
    pub source_ms: u64,
    pub receipt_ms: u64,
}

impl VenueBook {
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.bid_px.is_finite()
            && self.ask_px.is_finite()
            && self.bid_sz.is_finite()
            && self.ask_sz.is_finite()
            && self.bid_px > 0.0
            && self.ask_px > self.bid_px
            && self.bid_sz > 0.0
            && self.ask_sz > 0.0
            && self.source_ms > 0
            && self.receipt_ms > 0
    }

    #[inline]
    pub fn mid(&self) -> f64 {
        0.5 * (self.bid_px + self.ask_px)
    }

    #[inline]
    pub fn microprice(&self, alpha_weight: f64) -> f64 {
        let mid = self.mid();
        let denom = self.bid_sz + self.ask_sz;
        if denom <= 0.0 {
            return mid;
        }
        let raw_micro = (self.bid_px * self.ask_sz + self.ask_px * self.bid_sz) / denom;
        mid + alpha_weight * (raw_micro - mid)
    }

    #[inline]
    pub fn is_fresh(&self, now_ms: u64, max_age_ms: u64, max_skew_ms: u64) -> bool {
        self.is_valid()
            && self.receipt_ms <= now_ms
            && now_ms.saturating_sub(self.receipt_ms) <= max_age_ms
            && self.source_ms <= now_ms.saturating_add(max_skew_ms)
            && now_ms.saturating_sub(self.source_ms) <= max_age_ms.saturating_add(max_skew_ms)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuoteActionKind {
    PlacePostOnly {
        side: OrderSide,
        price: f64,
        qty: f64,
        order_seq: u64,
    },
    Cancel {
        side: OrderSide,
        order_seq: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HedgeDispatch {
    pub hedge_id: u64,
    pub side: OrderSide,
    pub qty: f64,
    pub limit_price: f64,
    pub retry_attempt: u32,
    pub ref_maker_px: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BookStepActions {
    pub quote_actions: [Option<QuoteActionKind>; 2],
    pub quote_action_len: u8,
    pub hedge_dispatch: Option<HedgeDispatch>,
    pub withdrew_stale: bool,
    pub stale_hedge_blocks: u32,
}

impl BookStepActions {
    #[inline]
    fn push_quote(&mut self, action: QuoteActionKind) {
        let idx = usize::from(self.quote_action_len);
        if idx < 2 {
            self.quote_actions[idx] = Some(action);
            self.quote_action_len += 1;
        }
    }

    #[inline]
    pub fn quote_slice(&self) -> &[Option<QuoteActionKind>] {
        &self.quote_actions[..usize::from(self.quote_action_len)]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotStatus {
    Empty,
    Active,
    CancelPending,
}

#[derive(Debug, Clone, Copy)]
struct MakerSlot {
    status: SlotStatus,
    order_seq: u64,
    price: f64,
    remaining_qty: f64,
}

impl Default for MakerSlot {
    fn default() -> Self {
        Self {
            status: SlotStatus::Empty,
            order_seq: 0,
            price: 0.0,
            remaining_qty: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingHedge {
    occupied: bool,
    hedge_id: u64,
    side: OrderSide,
    qty: f64,
    exec_at_ms: u64,
    retry_attempt: u32,
    ref_maker_px: f64,
}

impl Default for PendingHedge {
    fn default() -> Self {
        Self {
            occupied: false,
            hedge_id: 0,
            side: OrderSide::Buy,
            qty: 0.0,
            exec_at_ms: 0,
            retry_attempt: 0,
            ref_maker_px: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct OpenLot {
    occupied: bool,
    side: OrderSide,
    qty: f64,
    px: f64,
}

impl Default for OpenLot {
    fn default() -> Self {
        Self {
            occupied: false,
            side: OrderSide::Buy,
            qty: 0.0,
            px: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct EngineMetricsSnapshot {
    pub last_callback_ms: u64,
    pub halted: bool,
    pub halt_reason: Option<HaltReason>,
    pub arc_confirmed_pos: f64,
    pub rh_confirmed_pos: f64,
    pub net_unhedged_pos: f64,
    /// Signed Lighter-RH quantity (buy > 0) below one dispatchable hedge, carried into the next
    /// hedge instead of being dropped.
    pub hedge_residual_qty: f64,
    pub arc_worst_long: f64,
    pub arc_worst_short: f64,
    pub rh_worst_long: f64,
    pub rh_worst_short: f64,
    pub pending_hedge_count: u32,
    pub pending_hedge_notional_usd: f64,
    pub arcus_volume_usd: f64,
    pub rh_volume_usd: f64,
    pub passive_fills: u64,
    pub hedges_dispatched: u64,
    pub hedges_completed: u64,
    pub orphan_retries: u64,
    pub consecutive_hedge_failures: u32,
    pub realized_spread_pnl_usd: f64,
    pub fees_usd: f64,
    pub rh_fees_reconciled: bool,
    pub fx_drag_usd: f64,
    pub realized_cash_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub cost_per_m_arcus_usd: f64,
    pub cost_per_m_combined_usd: f64,
    pub basis_ewma_bps: f64,
}

#[inline]
pub fn round_price_to_tick(raw_px: f64, tick_size: f64, side: OrderSide) -> f64 {
    if !raw_px.is_finite() || raw_px <= 0.0 || !tick_size.is_finite() || tick_size <= 0.0 {
        return 0.0;
    }
    let scaled = raw_px / tick_size;
    let ticks = match side {
        OrderSide::Buy => (scaled + 1e-9).floor(),
        OrderSide::Sell => (scaled - 1e-9).ceil(),
    };
    if ticks <= 0.0 { 0.0 } else { ticks * tick_size }
}

#[inline]
pub fn round_qty_down_to_lot(raw_qty: f64, lot_size: f64) -> f64 {
    if !raw_qty.is_finite() || raw_qty <= 0.0 || !lot_size.is_finite() || lot_size <= 0.0 {
        return 0.0;
    }
    let lots = ((raw_qty / lot_size) + 1e-9).floor();
    if lots <= 0.0 { 0.0 } else { lots * lot_size }
}

/// Zero-allocation hot-path strategy state machine for Method 2.
pub struct ArcusRhTurnoverEngine {
    cfg: ArcusRhTurnoverConfig,
    start_ms: Option<u64>,
    last_callback_ms: u64,
    last_book_update_ms: u64,
    last_rh_micro_px: f64,
    rh_slow_ewma_px: f64,
    basis_ewma_bps: f64,
    basis_initialized: bool,
    last_arc_mid: f64,
    last_rh_mid: f64,

    // Peg guard
    last_peg_mid: f64,
    last_peg_ms: u64,
    has_peg: bool,

    // Arcus & Lighter-RH positions and reservations
    arc_confirmed_pos: f64,
    rh_confirmed_pos: f64,
    slots: [MakerSlot; 2],
    next_order_seq: u64,
    next_hedge_id: u64,

    pending_hedges: [PendingHedge; MAX_PENDING_HEDGES],
    in_flight_hedge: Option<PendingHedge>,
    /// Signed Lighter-RH hedge quantity (buy > 0) too small to dispatch: below `min_order_size`
    /// after lot rounding, or the sub-lot remainder of a dispatch. Counted as worst-case RH
    /// exposure and added to the next hedge, so no fill is ever left unhedged by rounding.
    hedge_residual_qty: f64,
    hedge_residual_ref_px: f64,
    open_lots: [OpenLot; MAX_LOTS_FIFO],

    // Counters & PnL ledger
    arcus_volume_usd: f64,
    rh_volume_usd: f64,
    passive_fills: u64,
    hedges_dispatched: u64,
    hedges_completed: u64,
    orphan_retries: u64,
    consecutive_hedge_failures: u32,
    realized_spread_pnl_usd: f64,
    fees_usd: f64,
    rh_fees_usd: f64,
    fx_drag_usd: f64,

    // Reconciled 60s real-fill cost breaker & live double-delay avoidance
    live_execution_mode: bool,
    reconciled_arcus_volume_usd: f64,
    reconciled_fees_usd: f64,
    rh_fees_reconciled: bool,
    last_cost_breaker_eval_ms: Option<u64>,
    last_cost_per_m_reconciled_usd: Option<f64>,

    // 4-24h funding-carry subsidized low-frequency rotation prototype state
    last_bbo_change_ms: u64,
    prev_arc_touch: Option<(f64, f64)>,
    prev_rh_touch: Option<(f64, f64)>,
    carry_next_side: OrderSide,
    carry_open_since_ms: Option<u64>,
    carry_open_side: Option<OrderSide>,
    arc_funding_bps_per_hr: Option<f64>,
    rh_funding_bps_per_hr: Option<f64>,

    halt_reason: Option<HaltReason>,
}

impl ArcusRhTurnoverEngine {
    pub fn new(cfg: ArcusRhTurnoverConfig) -> Result<Self> {
        cfg.validate()?;
        Ok(Self {
            cfg,
            start_ms: None,
            last_callback_ms: 0,
            last_book_update_ms: 0,
            last_rh_micro_px: 0.0,
            rh_slow_ewma_px: 0.0,
            basis_ewma_bps: 0.0,
            basis_initialized: false,
            last_arc_mid: 0.0,
            last_rh_mid: 0.0,
            last_peg_mid: 1.0,
            last_peg_ms: 0,
            has_peg: false,
            arc_confirmed_pos: 0.0,
            rh_confirmed_pos: 0.0,
            slots: [MakerSlot::default(); 2],
            next_order_seq: 1,
            next_hedge_id: 1,
            pending_hedges: [PendingHedge::default(); MAX_PENDING_HEDGES],
            in_flight_hedge: None,
            hedge_residual_qty: 0.0,
            hedge_residual_ref_px: 0.0,
            open_lots: [OpenLot::default(); MAX_LOTS_FIFO],
            arcus_volume_usd: 0.0,
            rh_volume_usd: 0.0,
            passive_fills: 0,
            hedges_dispatched: 0,
            hedges_completed: 0,
            orphan_retries: 0,
            consecutive_hedge_failures: 0,
            realized_spread_pnl_usd: 0.0,
            fees_usd: 0.0,
            rh_fees_usd: 0.0,
            fx_drag_usd: 0.0,
            live_execution_mode: false,
            reconciled_arcus_volume_usd: 0.0,
            reconciled_fees_usd: 0.0,
            rh_fees_reconciled: false,
            last_cost_breaker_eval_ms: None,
            last_cost_per_m_reconciled_usd: None,
            last_bbo_change_ms: 0,
            prev_arc_touch: None,
            prev_rh_touch: None,
            carry_next_side: OrderSide::Buy,
            carry_open_since_ms: None,
            carry_open_side: None,
            arc_funding_bps_per_hr: None,
            rh_funding_bps_per_hr: None,
            halt_reason: None,
        })
    }

    /// Construct a live-canary engine that avoids double-sleeping `330 ms` on top of RH's
    /// `300 ms` venue speed-bump (`effective_pre_send_hedge_delay_ms() == 0`) and gates the
    /// `$/M` cost circuit breaker on 60 s reconciled exchange fills.
    pub fn new_live(mut cfg: ArcusRhTurnoverConfig) -> Result<Self> {
        cfg.use_reconciled_cost_breaker = true;
        let mut eng = Self::new(cfg)?;
        eng.live_execution_mode = true;
        Ok(eng)
    }

    /// Pre-send delay added locally after an Arcus passive fill before dispatching the RH IOC.
    ///
    /// Offline deterministic replay (`live_execution_mode = false`) uses
    /// [`ArcusRhTurnoverConfig::effective_replay_hedge_delay_ms`] (`330 ms` default, modeling RH's
    /// `300 ms` speed-bump + RTT). Live execution (`live_execution_mode = true`) uses
    /// `live_hedge_dispatch_delay_ms` (`0 ms` default) so RH IOC hedges dispatch immediately
    /// without stacking `330 ms` on top of RH's `300 ms` venue speed-bump.
    #[inline]
    pub fn effective_pre_send_hedge_delay_ms(&self) -> u64 {
        if self.live_execution_mode {
            self.cfg.live_hedge_dispatch_delay_ms
        } else {
            self.cfg.effective_replay_hedge_delay_ms()
        }
    }

    /// Update observed hourly funding rates (`bps / hour`, positive = longs pay shorts) for
    /// the `4-24h` funding-carry subsidized rotation prototype.
    pub fn on_funding_rates(
        &mut self,
        now_ms: u64,
        arc_rate_bps_per_hr: f64,
        rh_rate_bps_per_hr: f64,
    ) -> Result<()> {
        self.check_monotonic_clock(now_ms)?;
        ensure!(
            arc_rate_bps_per_hr.is_finite() && rh_rate_bps_per_hr.is_finite(),
            "funding rates must be finite"
        );
        self.arc_funding_bps_per_hr = Some(arc_rate_bps_per_hr);
        self.rh_funding_bps_per_hr = Some(rh_rate_bps_per_hr);
        Ok(())
    }

    /// Accumulated Arcus-side fees (real exchange fill fees when supplied, else configured rate).
    #[inline]
    pub fn arcus_fees_usd(&self) -> f64 {
        self.fees_usd - self.rh_fees_usd
    }

    /// Recalculate `$/M` cost from real reconciled exchange fills (invoked every `60 s`
    /// non-blockingly) and trip `CostPerMillionBreached` if over cap.
    /// When `reconciled_rh_fees_usd` is `None`, configured `self.rh_fees_usd` is used and
    /// `metrics().rh_fees_reconciled` remains `false`.
    pub fn evaluate_reconciled_cost_breaker_with_rh(
        &mut self,
        now_ms: u64,
        reconciled_arcus_volume_usd: f64,
        reconciled_arcus_fees_usd: f64,
        reconciled_rh_fees_usd: Option<f64>,
    ) -> Result<Option<f64>> {
        self.check_monotonic_clock(now_ms)?;
        ensure!(
            reconciled_arcus_volume_usd.is_finite()
                && reconciled_arcus_volume_usd >= 0.0
                && reconciled_arcus_fees_usd.is_finite()
                && reconciled_rh_fees_usd.is_none_or(|v| v.is_finite()),
            "reconciled cost inputs must be finite and volume >= 0"
        );
        self.reconciled_arcus_volume_usd = reconciled_arcus_volume_usd;
        let rh_fee = match reconciled_rh_fees_usd {
            Some(v) => {
                self.rh_fees_reconciled = true;
                v
            }
            None => {
                self.rh_fees_reconciled = false;
                self.rh_fees_usd
            }
        };
        self.reconciled_fees_usd = reconciled_arcus_fees_usd + rh_fee;
        self.last_cost_breaker_eval_ms = Some(now_ms);
        let realized_cash =
            self.realized_spread_pnl_usd - self.reconciled_fees_usd - self.fx_drag_usd;
        if reconciled_arcus_volume_usd >= self.cfg.min_cost_breaker_volume_usd
            && reconciled_arcus_volume_usd > 0.0
        {
            let cost_per_m = (-realized_cash / reconciled_arcus_volume_usd) * 1_000_000.0;
            self.last_cost_per_m_reconciled_usd = Some(cost_per_m);
            if cost_per_m > self.cfg.max_cost_per_million_usd {
                self.latch_halt(HaltReason::CostPerMillionBreached);
            }
            Ok(Some(cost_per_m))
        } else {
            self.last_cost_per_m_reconciled_usd = None;
            Ok(None)
        }
    }

    pub fn evaluate_reconciled_cost_breaker(
        &mut self,
        now_ms: u64,
        reconciled_arcus_volume_usd: f64,
        reconciled_arcus_fees_usd: f64,
    ) -> Result<Option<f64>> {
        self.evaluate_reconciled_cost_breaker_with_rh(
            now_ms,
            reconciled_arcus_volume_usd,
            reconciled_arcus_fees_usd,
            None,
        )
    }

    #[inline]
    pub fn config(&self) -> &ArcusRhTurnoverConfig {
        &self.cfg
    }

    #[inline]
    pub fn is_halted(&self) -> bool {
        self.halt_reason.is_some()
    }

    #[inline]
    pub fn halt_reason(&self) -> Option<HaltReason> {
        self.halt_reason
    }

    #[inline]
    pub fn latch_external_halt(&mut self) {
        self.latch_halt(HaltReason::ExternalHalt);
    }

    /// Latch `reason`. A halt that permits a hedge drain is replaced by any later reason (the
    /// latest budget or exposure breaker is reported, as before), but never replaces a halt
    /// that forbids a drain (hedge failure, clock regression, external). So once the loop must
    /// exit without draining, no later breaker can re-enable the drain.
    #[inline]
    pub fn latch_halt(&mut self, reason: HaltReason) {
        match self.halt_reason {
            Some(current) if !current.permits_hedge_drain() => {}
            _ => self.halt_reason = Some(reason),
        }
    }

    /// Whether the live loop may keep running briefly after this halt to dispatch queued
    /// Lighter-RH hedges. Budget and exposure breakers qualify: a halted engine quotes nothing
    /// and cancels its slots, so the drain only reduces exposure. Hedge-failure halts, clock
    /// regression and external (I/O or venue) halts exit at once, because retrying a failing
    /// hedge or acting on an untrusted clock or venue state is not safe.
    #[inline]
    pub fn halt_permits_hedge_drain(&self) -> bool {
        self.halt_reason
            .is_some_and(HaltReason::permits_hedge_drain)
    }

    /// Halt with `CostBreakerStale` once `max_cost_breaker_stale_ms` has passed since the last
    /// completed reconciled `$/M` evaluation (or `baseline_ms` before the first one). Returns
    /// `true` when the engine is halted for this reason.
    pub fn enforce_cost_breaker_freshness(&mut self, now_ms: u64, baseline_ms: u64) -> bool {
        let last = self.last_cost_breaker_eval_ms.unwrap_or(baseline_ms);
        if now_ms.saturating_sub(last) > self.cfg.max_cost_breaker_stale_ms
            && self.halt_reason.is_none()
        {
            self.halt_reason = Some(HaltReason::CostBreakerStale);
        }
        self.halt_reason == Some(HaltReason::CostBreakerStale)
    }

    #[inline]
    fn check_monotonic_clock(&mut self, now_ms: u64) -> Result<()> {
        if now_ms == 0 || now_ms < self.last_callback_ms {
            self.latch_halt(HaltReason::ClockRegression);
            bail!(
                "monotonic clock regression: now_ms={now_ms} < last_callback_ms={}",
                self.last_callback_ms
            );
        }
        self.last_callback_ms = now_ms;
        Ok(())
    }

    /// Sync authoritative confirmed positions at startup/reconciliation boundary.
    pub fn reconcile_positions(&mut self, now_ms: u64, arc_pos: f64, rh_pos: f64) -> Result<()> {
        self.check_monotonic_clock(now_ms)?;
        ensure!(
            arc_pos.is_finite() && rh_pos.is_finite(),
            "positions must be finite"
        );
        self.arc_confirmed_pos = arc_pos;
        self.rh_confirmed_pos = rh_pos;
        Ok(())
    }

    /// Update USDG/USDC peg mid and enforce divergence / staleness guard.
    pub fn on_usdg_usdc_peg(&mut self, now_ms: u64, peg_mid: f64) -> Result<()> {
        self.check_monotonic_clock(now_ms)?;
        if !peg_mid.is_finite() || peg_mid <= 0.0 {
            self.latch_halt(HaltReason::UsdgUsdcDivergence);
            bail!("invalid USDG/USDC peg price {peg_mid}");
        }
        self.last_peg_mid = peg_mid;
        self.last_peg_ms = now_ms;
        self.has_peg = true;
        let div_bps = (peg_mid - 1.0).abs() * 10_000.0;
        if div_bps > self.cfg.max_usdg_usdc_divergence_bps {
            self.latch_halt(HaltReason::UsdgUsdcDivergence);
        }
        Ok(())
    }

    #[inline]
    fn check_peg_guard(&mut self, now_ms: u64) {
        if self.has_peg {
            let div_bps = (self.last_peg_mid - 1.0).abs() * 10_000.0;
            if div_bps > self.cfg.max_usdg_usdc_divergence_bps
                || now_ms.saturating_sub(self.last_peg_ms) > self.cfg.max_peg_age_ms
            {
                self.latch_halt(HaltReason::UsdgUsdcDivergence);
            }
        } else if self.cfg.require_fresh_usdg_usdc_peg {
            self.latch_halt(HaltReason::UsdgUsdcDivergence);
        }
    }

    #[inline]
    fn pending_hedge_exposure(&self) -> (f64, f64, u32, f64) {
        let mut buy_qty = 0.0;
        let mut sell_qty = 0.0;
        let mut count = 0_u32;
        let mut orphan_notional = 0.0;
        let ref_px = if self.last_arc_mid > 0.0 {
            self.last_arc_mid
        } else {
            self.last_rh_mid
        };

        for h in &self.pending_hedges {
            if h.occupied && h.qty > 1e-12 {
                count += 1;
                let px = if ref_px > 0.0 { ref_px } else { h.ref_maker_px };
                orphan_notional += h.qty * px;
                match h.side {
                    OrderSide::Buy => buy_qty += h.qty,
                    OrderSide::Sell => sell_qty += h.qty,
                }
            }
        }
        if let Some(h) = self.in_flight_hedge
            && h.occupied
            && h.qty > 1e-12
        {
            count += 1;
            let px = if ref_px > 0.0 { ref_px } else { h.ref_maker_px };
            orphan_notional += h.qty * px;
            match h.side {
                OrderSide::Buy => buy_qty += h.qty,
                OrderSide::Sell => sell_qty += h.qty,
            }
        }
        // The residual is not a queued hedge (not counted), but it is exposure the RH leg still
        // has to take on.
        let residual = self.hedge_residual_qty;
        if residual.abs() > 1e-12 {
            let px = if ref_px > 0.0 {
                ref_px
            } else {
                self.hedge_residual_ref_px
            };
            orphan_notional += residual.abs() * px;
            if residual > 0.0 {
                buy_qty += residual;
            } else {
                sell_qty -= residual;
            }
        }
        (buy_qty, sell_qty, count, orphan_notional)
    }

    #[inline]
    pub fn arc_worst_case_bounds(&self) -> (f64, f64) {
        let buy_reserved = if self.slots[0].status != SlotStatus::Empty {
            self.slots[0].remaining_qty
        } else {
            0.0
        };
        let sell_reserved = if self.slots[1].status != SlotStatus::Empty {
            self.slots[1].remaining_qty
        } else {
            0.0
        };
        (
            self.arc_confirmed_pos + buy_reserved,
            self.arc_confirmed_pos - sell_reserved,
        )
    }

    /// Signed Lighter-RH quantity (buy > 0) the engine still intends to trade: queued and
    /// in-flight hedges plus the carried sub-lot residual. A self-consistent engine has
    /// `net_unhedged_pos + pending_hedge_net_qty() == 0`.
    pub fn pending_hedge_net_qty(&self) -> f64 {
        let (buy, sell, _, _) = self.pending_hedge_exposure();
        buy - sell
    }

    #[inline]
    pub fn rh_worst_case_bounds(&self) -> (f64, f64) {
        let (buy_pend, sell_pend, _, _) = self.pending_hedge_exposure();
        (
            self.rh_confirmed_pos + buy_pend,
            self.rh_confirmed_pos - sell_pend,
        )
    }

    #[inline]
    pub fn unrealized_pnl_usd(&self) -> f64 {
        let mark = if self.last_rh_mid > 0.0 {
            self.last_rh_mid
        } else {
            self.last_arc_mid
        };
        if mark <= 0.0 {
            return 0.0;
        }
        let mut pnl = 0.0;
        for lot in &self.open_lots {
            if lot.occupied && lot.qty > 1e-12 {
                pnl += lot.side.sign() * (mark - lot.px) * lot.qty;
            }
        }
        pnl
    }

    #[inline]
    pub fn realized_cash_pnl_usd(&self) -> f64 {
        self.realized_spread_pnl_usd - self.fees_usd - self.fx_drag_usd
    }

    #[inline]
    pub fn total_equity_pnl_usd(&self) -> f64 {
        self.realized_cash_pnl_usd() + self.unrealized_pnl_usd()
    }

    #[inline]
    fn check_risk_breakers(&mut self) {
        let (_, _, _, orphan_notional) = self.pending_hedge_exposure();
        if orphan_notional > self.cfg.max_orphan_notional_usd + 1e-9 {
            self.latch_halt(HaltReason::ExcessOrphanNotional);
            return;
        }
        let ref_px = if self.last_arc_mid > 0.0 {
            self.last_arc_mid
        } else {
            self.last_rh_mid
        };
        let net_unhedged = self.arc_confirmed_pos + self.rh_confirmed_pos;
        if ref_px > 0.0
            && net_unhedged.abs() * ref_px > self.cfg.effective_max_net_unhedged_usd() + 1e-9
        {
            self.latch_halt(HaltReason::NetUnhedgedLimit);
            return;
        }
        if self.total_equity_pnl_usd() < -self.cfg.max_daily_loss_usd {
            self.latch_halt(HaltReason::DailyLossLimit);
            return;
        }
        if !self.cfg.use_reconciled_cost_breaker
            && self.arcus_volume_usd >= self.cfg.min_cost_breaker_volume_usd
            && self.arcus_volume_usd > 0.0
        {
            let cost_per_m = (-self.realized_cash_pnl_usd() / self.arcus_volume_usd) * 1_000_000.0;
            if cost_per_m > self.cfg.max_cost_per_million_usd {
                self.latch_halt(HaltReason::CostPerMillionBreached);
            }
        }
    }

    #[inline]
    fn cancel_active_slots(&mut self, actions: &mut BookStepActions) {
        for (idx, side) in [(0_usize, OrderSide::Buy), (1_usize, OrderSide::Sell)] {
            if self.slots[idx].status == SlotStatus::Active {
                self.slots[idx].status = SlotStatus::CancelPending;
                actions.push_quote(QuoteActionKind::Cancel {
                    side,
                    order_seq: self.slots[idx].order_seq,
                });
            }
        }
    }

    #[inline]
    fn enqueue_pending_hedge(
        &mut self,
        side: OrderSide,
        qty: f64,
        exec_at_ms: u64,
        retry_attempt: u32,
        ref_maker_px: f64,
    ) -> Result<()> {
        for slot in &mut self.pending_hedges {
            if !slot.occupied {
                let hedge_id = self.next_hedge_id;
                self.next_hedge_id = self.next_hedge_id.wrapping_add(1);
                *slot = PendingHedge {
                    occupied: true,
                    hedge_id,
                    side,
                    qty,
                    exec_at_ms,
                    retry_attempt,
                    ref_maker_px,
                };
                return Ok(());
            }
        }
        self.latch_halt(HaltReason::ExcessOrphanNotional);
        bail!("pending hedge queue full (max {MAX_PENDING_HEDGES})");
    }

    /// Queue a Lighter-RH hedge of `qty` on `side` netted with the carried residual.
    ///
    /// Only a lot-rounded quantity of at least `min_order_size` is queued; whatever is left
    /// (sub-lot remainder, or a total below the venue minimum) stays in `hedge_residual_qty` and
    /// joins the next hedge. A hedge is therefore never dispatched with zero size, and rounding
    /// never silently drops exposure. Returns the queued quantity (`0.0` if all was carried).
    fn enqueue_hedge_with_residual(
        &mut self,
        side: OrderSide,
        qty: f64,
        exec_at_ms: u64,
        retry_attempt: u32,
        ref_maker_px: f64,
    ) -> Result<f64> {
        let signed = self.hedge_residual_qty + side.sign() * qty;
        let hedge_side = if signed >= 0.0 {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };
        let dispatchable = round_qty_down_to_lot(signed.abs(), self.cfg.lot_size);
        if dispatchable + 1e-12 >= self.cfg.min_order_size && dispatchable > 0.0 {
            self.enqueue_pending_hedge(
                hedge_side,
                dispatchable,
                exec_at_ms,
                retry_attempt,
                ref_maker_px,
            )?;
            let rest = signed - hedge_side.sign() * dispatchable;
            self.hedge_residual_qty = if rest.abs() <= 1e-12 { 0.0 } else { rest };
            if self.hedge_residual_qty.abs() > 1e-12 {
                self.hedge_residual_ref_px = ref_maker_px;
            }
            return Ok(dispatchable);
        }
        self.hedge_residual_qty = if signed.abs() <= 1e-12 { 0.0 } else { signed };
        if self.hedge_residual_qty.abs() > 1e-12 {
            self.hedge_residual_ref_px = ref_maker_px;
        }
        Ok(0.0)
    }

    #[inline]
    fn apply_fifo_lot(&mut self, side: OrderSide, mut qty: f64, px: f64) {
        // Match against opposite-side open lots first.
        for lot in &mut self.open_lots {
            if qty <= 1e-12 {
                break;
            }
            if lot.occupied && lot.side != side && lot.qty > 1e-12 {
                let matched = qty.min(lot.qty);
                let pnl = lot.side.sign() * (px - lot.px) * matched;
                self.realized_spread_pnl_usd += pnl;
                lot.qty -= matched;
                qty -= matched;
                if lot.qty <= 1e-12 {
                    lot.occupied = false;
                    lot.qty = 0.0;
                }
            }
        }
        // Any remaining residual creates/merges a same-side open lot.
        if qty > 1e-12 {
            for lot in &mut self.open_lots {
                if !lot.occupied {
                    *lot = OpenLot {
                        occupied: true,
                        side,
                        qty,
                        px,
                    };
                    return;
                }
            }
        }
    }

    /// Advance pending hedges only (used on hedge-only book updates without re-quoting maker).
    pub fn on_book_hedges_only(
        &mut self,
        now_ms: u64,
        arc_book: VenueBook,
        rh_book: VenueBook,
    ) -> Result<BookStepActions> {
        self.check_monotonic_clock(now_ms)?;
        if self.start_ms.is_none() {
            self.start_ms = Some(now_ms);
        }
        let mut actions = BookStepActions::default();
        if let Some(end_ms) = self.cfg.declared_end_ms
            && now_ms > end_ms
        {
            return Ok(actions);
        }
        let rh_fresh = rh_book.is_fresh(
            now_ms,
            self.cfg.max_book_age_ms,
            self.cfg.max_venue_clock_skew_ms,
        );
        if arc_book.is_fresh(
            now_ms,
            self.cfg.max_book_age_ms,
            self.cfg.max_venue_clock_skew_ms,
        ) {
            self.last_arc_mid = arc_book.mid();
        }
        if rh_fresh {
            self.last_rh_mid = rh_book.mid();
        }
        self.check_peg_guard(now_ms);
        self.check_risk_breakers();
        if !rh_fresh {
            let stale_backoff_ms = self.cfg.effective_replay_hedge_delay_ms();
            for h in &mut self.pending_hedges {
                if h.occupied && h.exec_at_ms <= now_ms {
                    h.exec_at_ms = now_ms.saturating_add(stale_backoff_ms);
                    h.retry_attempt = h.retry_attempt.saturating_add(1);
                    self.orphan_retries += 1;
                    actions.stale_hedge_blocks += 1;
                }
            }
        } else if self.in_flight_hedge.is_none() {
            let mut best_idx: Option<usize> = None;
            let mut best_ts = u64::MAX;
            for (idx, h) in self.pending_hedges.iter().enumerate() {
                if h.occupied && h.exec_at_ms <= now_ms && h.exec_at_ms < best_ts {
                    best_ts = h.exec_at_ms;
                    best_idx = Some(idx);
                }
            }
            if let Some(idx) = best_idx {
                let mut h = self.pending_hedges[idx];
                self.pending_hedges[idx].occupied = false;
                let slip = self.cfg.hedge_slippage_bps / 10_000.0;
                let raw_limit = match h.side {
                    OrderSide::Buy => rh_book.ask_px * (1.0 + slip),
                    OrderSide::Sell => rh_book.bid_px * (1.0 - slip),
                };
                let limit_price =
                    round_price_to_tick(raw_limit, self.cfg.tick_size, h.side.opposite());
                let capped_limit = if limit_price > 0.0 {
                    limit_price
                } else {
                    match h.side {
                        OrderSide::Buy => rh_book.ask_px,
                        OrderSide::Sell => rh_book.bid_px,
                    }
                };
                h.occupied = true;
                self.in_flight_hedge = Some(h);
                self.hedges_dispatched += 1;
                actions.hedge_dispatch = Some(HedgeDispatch {
                    hedge_id: h.hedge_id,
                    side: h.side,
                    qty: h.qty,
                    limit_price: capped_limit,
                    retry_attempt: h.retry_attempt,
                    ref_maker_px: h.ref_maker_px,
                });
            }
        }
        Ok(actions)
    }

    /// Process synchronized or latest venue BBO snapshots. Allocation-free hot path.
    pub fn on_book(
        &mut self,
        now_ms: u64,
        arc_book: VenueBook,
        rh_book: VenueBook,
    ) -> Result<BookStepActions> {
        self.check_monotonic_clock(now_ms)?;
        if self.start_ms.is_none() {
            self.start_ms = Some(now_ms);
        }
        let mut actions = BookStepActions::default();

        if let Some(end_ms) = self.cfg.declared_end_ms
            && now_ms > end_ms
        {
            return Ok(actions);
        }

        let arc_fresh = arc_book.is_fresh(
            now_ms,
            self.cfg.max_book_age_ms,
            self.cfg.max_venue_clock_skew_ms,
        );
        let rh_fresh = rh_book.is_fresh(
            now_ms,
            self.cfg.max_book_age_ms,
            self.cfg.max_venue_clock_skew_ms,
        );

        if arc_fresh {
            self.last_arc_mid = arc_book.mid();
        }
        if rh_fresh {
            self.last_rh_mid = rh_book.mid();
        }

        self.check_peg_guard(now_ms);
        self.check_risk_breakers();

        // Dispatch due hedge whenever RH book is fresh, even if Arcus book is stale or halted.
        // If RH book is stale when a hedge is due, block & re-queue with `+hedge_delay_ms` (never 0 ms).
        if !rh_fresh {
            let stale_backoff_ms = self.cfg.effective_replay_hedge_delay_ms();
            for h in &mut self.pending_hedges {
                if h.occupied && h.exec_at_ms <= now_ms {
                    h.exec_at_ms = now_ms.saturating_add(stale_backoff_ms);
                    h.retry_attempt = h.retry_attempt.saturating_add(1);
                    self.orphan_retries += 1;
                    actions.stale_hedge_blocks += 1;
                }
            }
        } else if self.in_flight_hedge.is_none() {
            let mut best_idx: Option<usize> = None;
            let mut best_ts = u64::MAX;
            for (idx, h) in self.pending_hedges.iter().enumerate() {
                if h.occupied && h.exec_at_ms <= now_ms && h.exec_at_ms < best_ts {
                    best_ts = h.exec_at_ms;
                    best_idx = Some(idx);
                }
            }
            if let Some(idx) = best_idx {
                let mut h = self.pending_hedges[idx];
                self.pending_hedges[idx].occupied = false;
                let slip = self.cfg.hedge_slippage_bps / 10_000.0;
                let raw_limit = match h.side {
                    OrderSide::Buy => rh_book.ask_px * (1.0 + slip),
                    OrderSide::Sell => rh_book.bid_px * (1.0 - slip),
                };
                let limit_price =
                    round_price_to_tick(raw_limit, self.cfg.tick_size, h.side.opposite());
                let capped_limit = if limit_price > 0.0 {
                    limit_price
                } else {
                    match h.side {
                        OrderSide::Buy => rh_book.ask_px,
                        OrderSide::Sell => rh_book.bid_px,
                    }
                };
                h.occupied = true;
                self.in_flight_hedge = Some(h);
                self.hedges_dispatched += 1;
                actions.hedge_dispatch = Some(HedgeDispatch {
                    hedge_id: h.hedge_id,
                    side: h.side,
                    qty: h.qty,
                    limit_price: capped_limit,
                    retry_attempt: h.retry_attempt,
                    ref_maker_px: h.ref_maker_px,
                });
            }
        }

        if !arc_fresh || !rh_fresh {
            self.cancel_active_slots(&mut actions);
            actions.withdrew_stale = true;
            return Ok(actions);
        }

        let arc_touch = (arc_book.bid_px, arc_book.ask_px);
        let rh_touch = (rh_book.bid_px, rh_book.ask_px);
        if self.prev_arc_touch != Some(arc_touch) || self.prev_rh_touch != Some(rh_touch) {
            self.prev_arc_touch = Some(arc_touch);
            self.prev_rh_touch = Some(rh_touch);
            self.last_bbo_change_ms = now_ms;
        }
        let quiet_elapsed_ms = now_ms.saturating_sub(self.last_bbo_change_ms);

        // Update causal microprice, lead impulse, and causal EWMA fair basis.
        let arc_micro = arc_book.microprice(self.cfg.microprice_alpha_weight);
        let rh_micro = rh_book.microprice(self.cfg.microprice_alpha_weight);
        let dt_ms = if self.last_book_update_ms > 0 {
            now_ms.saturating_sub(self.last_book_update_ms) as f64
        } else {
            0.0
        };
        self.last_book_update_ms = now_ms;

        if !self.basis_initialized {
            self.basis_ewma_bps = (arc_micro / rh_micro - 1.0) * 10_000.0;
            self.rh_slow_ewma_px = rh_micro;
            self.last_rh_micro_px = rh_micro;
            self.basis_initialized = true;
        } else {
            let alpha_basis = if dt_ms > 0.0 {
                1.0 - (-dt_ms / self.cfg.basis_ewma_tau_ms).exp()
            } else {
                0.0
            };
            let inst_basis_bps = (arc_micro / rh_micro - 1.0) * 10_000.0;
            self.basis_ewma_bps += alpha_basis * (inst_basis_bps - self.basis_ewma_bps);

            let alpha_lead = if dt_ms > 0.0 {
                1.0 - (-dt_ms / self.cfg.lead_ewma_tau_ms).exp()
            } else {
                0.0
            };
            self.rh_slow_ewma_px += alpha_lead * (rh_micro - self.rh_slow_ewma_px);
            self.last_rh_micro_px = rh_micro;
        }

        let in_warmup = self
            .start_ms
            .is_some_and(|s| now_ms.saturating_sub(s) < self.cfg.warmup_ms);
        if self.halt_reason.is_some() || in_warmup {
            self.cancel_active_slots(&mut actions);
            return Ok(actions);
        }

        let in_drain = match (self.cfg.declared_end_ms, self.cfg.terminal_drain_ms) {
            (Some(end_ms), Some(drain_ms)) => now_ms >= end_ms.saturating_sub(drain_ms),
            _ => false,
        };

        // Compute anchored fair value & reservation shift (via spread_floor module).
        let Some(tquotes) = compute_target_quotes_for_cfg(
            &self.cfg,
            arc_book,
            rh_book,
            rh_micro,
            self.rh_slow_ewma_px,
            self.basis_ewma_bps,
            self.arc_confirmed_pos,
        ) else {
            self.cancel_active_slots(&mut actions);
            actions.withdrew_stale = true;
            return Ok(actions);
        };
        let (target_bid_px, target_ask_px) = (tquotes.target_bid_px, tquotes.target_ask_px);

        let (arc_worst_long, arc_worst_short) = self.arc_worst_case_bounds();
        let (rh_worst_long, rh_worst_short) = self.rh_worst_case_bounds();
        let max_base_pos = self.cfg.max_inventory_usd / arc_book.mid();

        // Inventory-reducing sizing: when open Arcus inventory is >= min_notional_usd,
        // the reducing side sizes to `min(|pos_usd|, clip_usd)` (always, and exclusively when `in_drain`).
        let pos_usd = self.arc_confirmed_pos.abs() * arc_book.mid();

        for (idx, side, target_px) in [
            (0_usize, OrderSide::Buy, target_bid_px),
            (1_usize, OrderSide::Sell, target_ask_px),
        ] {
            let other_px = if side == OrderSide::Buy {
                target_ask_px
            } else {
                target_bid_px
            };
            let non_crossing_pair = target_px > 0.0
                && (side == OrderSide::Buy && (other_px <= 0.0 || target_px < other_px)
                    || side == OrderSide::Sell && (other_px <= 0.0 || target_px > other_px));

            // Worst-case exposure room on BOTH Arcus AND Lighter-RH (hedge goes opposite side!).
            // Exclude this slot's own active reservation so an open order does not consume its own
            // headroom and self-cancel when `clip_usd` is close to `max_inventory_usd`.
            let own_reserved = if self.slots[idx].status == SlotStatus::Active {
                self.slots[idx].remaining_qty
            } else {
                0.0
            };
            let room_base = match side {
                OrderSide::Buy => {
                    let arc_room = max_base_pos - (arc_worst_long - own_reserved);
                    let rh_room = max_base_pos + rh_worst_short;
                    arc_room.min(rh_room)
                }
                OrderSide::Sell => {
                    let arc_room = max_base_pos + (arc_worst_short + own_reserved);
                    let rh_room = max_base_pos - rh_worst_long;
                    arc_room.min(rh_room)
                }
            };
            let is_reducing = match side {
                OrderSide::Buy => {
                    self.arc_confirmed_pos < -1e-9 && pos_usd >= self.cfg.min_notional_usd
                }
                OrderSide::Sell => {
                    self.arc_confirmed_pos > 1e-9 && pos_usd >= self.cfg.min_notional_usd
                }
            };
            let carry_allows_side = if self.cfg.carry_rotation.enabled {
                let cr = self.cfg.carry_rotation;
                let max_spr = f64::from(cr.max_spread_ticks) * self.cfg.tick_size + 1e-9;
                let spread_ok = (arc_book.ask_px - arc_book.bid_px) <= max_spr
                    && (rh_book.ask_px - rh_book.bid_px) <= max_spr;
                let quiet_ok = quiet_elapsed_ms >= cr.quiet_book_ms;
                let carrying = self.arc_confirmed_pos.abs() > 1e-9;
                if carrying {
                    if !is_reducing {
                        false
                    } else {
                        let hold_ms = self
                            .carry_open_since_ms
                            .map_or(0, |t0| now_ms.saturating_sub(t0));
                        if hold_ms >= cr.max_hold_ms {
                            true
                        } else if spread_ok && quiet_ok {
                            hold_ms >= cr.min_hold_ms
                                || carry_early_profit_exit_ready(
                                    self.cfg.immediate_hedge_pricing.carry_profit_exit_bps,
                                    self.arc_confirmed_pos,
                                    self.arc_confirmed_pos + self.rh_confirmed_pos,
                                    self.unrealized_pnl_usd(),
                                    rh_book,
                                    target_bid_px,
                                    target_ask_px,
                                    self.cfg.arcus_maker_fee_bps
                                        + self.cfg.rh_taker_fee_bps
                                        + self.cfg.fx_drag_bps,
                                )
                        } else {
                            false
                        }
                    }
                } else if cr.alternate_sides && side != self.carry_next_side {
                    false
                } else {
                    let carry_ok = match (self.arc_funding_bps_per_hr, self.rh_funding_bps_per_hr) {
                        (Some(arc_r), Some(rh_r)) => {
                            // Long Arcus / Short RH receives `rh_r - arc_r` bps/hr; Short Arcus / Long RH receives `arc_r - rh_r`.
                            let hourly_carry = side.sign() * (rh_r - arc_r);
                            let hold_hours = (cr.min_hold_ms as f64) / 3_600_000.0;
                            hourly_carry * hold_hours >= cr.min_net_carry_bps
                        }
                        _ => cr.min_net_carry_bps <= 0.0,
                    };
                    spread_ok && quiet_ok && carry_ok
                }
            } else {
                true
            };
            let open_depth_ok = match side {
                OrderSide::Buy => tquotes.bid_open_allowed,
                OrderSide::Sell => tquotes.ask_open_allowed,
            };
            let desired_qty = if non_crossing_pair
                && room_base > 0.0
                && carry_allows_side
                && (is_reducing || open_depth_ok)
            {
                if is_reducing {
                    let target_usd = pos_usd.min(self.cfg.clip_usd);
                    let mut q = round_qty_down_to_lot(
                        (target_usd / target_px).min(self.arc_confirmed_pos.abs()),
                        self.cfg.lot_size,
                    );
                    if q < self.cfg.min_order_size || q * target_px < self.cfg.min_notional_usd {
                        let full_q =
                            round_qty_down_to_lot(self.arc_confirmed_pos.abs(), self.cfg.lot_size);
                        if full_q * target_px <= self.cfg.clip_usd + 1e-9 {
                            q = full_q;
                        }
                    }
                    if q >= self.cfg.min_order_size && q * target_px >= self.cfg.min_notional_usd {
                        q
                    } else {
                        0.0
                    }
                } else if in_drain {
                    0.0
                } else {
                    let raw_qty = (self.cfg.clip_usd / target_px).min(room_base);
                    let q = round_qty_down_to_lot(raw_qty, self.cfg.lot_size);
                    if q >= self.cfg.min_order_size && q * target_px >= self.cfg.min_notional_usd {
                        q
                    } else {
                        0.0
                    }
                }
            } else {
                0.0
            };

            match self.slots[idx].status {
                SlotStatus::CancelPending => {
                    // Wait for cancel ack or passive fill; never overwrite a cancel-in-flight slot.
                }
                SlotStatus::Active => {
                    let drifted = should_requote_active_slot(
                        side,
                        self.slots[idx].price,
                        target_px,
                        self.cfg.tick_size,
                        self.cfg.requote_threshold_ticks,
                        self.cfg.adverse_requote_threshold_ticks,
                    );
                    let size_mismatch_in_drain =
                        in_drain && (self.slots[idx].remaining_qty - desired_qty).abs() > 1e-9;
                    let exceeds_room = self.slots[idx].remaining_qty > room_base + 1e-9;
                    let invalid_now = desired_qty <= 0.0
                        || size_mismatch_in_drain
                        || exceeds_room
                        || (side == OrderSide::Buy && self.slots[idx].price >= arc_book.ask_px)
                        || (side == OrderSide::Sell && self.slots[idx].price <= arc_book.bid_px);
                    if invalid_now || drifted {
                        self.slots[idx].status = SlotStatus::CancelPending;
                        actions.push_quote(QuoteActionKind::Cancel {
                            side,
                            order_seq: self.slots[idx].order_seq,
                        });
                    }
                }
                SlotStatus::Empty => {
                    if desired_qty > 0.0 {
                        let order_seq = self.next_order_seq;
                        self.next_order_seq = self.next_order_seq.wrapping_add(1);
                        self.slots[idx] = MakerSlot {
                            status: SlotStatus::Active,
                            order_seq,
                            price: target_px,
                            remaining_qty: desired_qty,
                        };
                        actions.push_quote(QuoteActionKind::PlacePostOnly {
                            side,
                            price: target_px,
                            qty: desired_qty,
                            order_seq,
                        });
                    }
                }
            }
        }

        Ok(actions)
    }

    /// Record a passive Arcus maker fill.
    ///
    /// Hard invariant: `on_passive_fill` takes strict precedence over any `CancelPending`
    /// state on that slot, preventing lost hedges or double-released exposure when a fill
    /// races with a cancel.
    pub fn on_passive_fill(
        &mut self,
        now_ms: u64,
        side: OrderSide,
        order_seq: Option<u64>,
        fill_qty: f64,
        fill_px: f64,
    ) -> Result<()> {
        self.on_passive_fill_with_actual_fee(now_ms, side, order_seq, fill_qty, fill_px, None)
    }

    /// Record a passive Arcus maker fill with optional authoritative exchange fee (`actual_fee_usd`).
    ///
    /// In live mode (`effective_pre_send_hedge_delay_ms()`), this schedules the hedge without
    /// actively sleeping `330 ms` on top of Lighter-RH's `300 ms` venue speed-bump.
    pub fn on_passive_fill_with_actual_fee(
        &mut self,
        now_ms: u64,
        side: OrderSide,
        order_seq: Option<u64>,
        fill_qty: f64,
        fill_px: f64,
        actual_fee_usd: Option<f64>,
    ) -> Result<()> {
        self.check_monotonic_clock(now_ms)?;
        ensure!(
            fill_qty.is_finite() && fill_qty > 0.0 && fill_px.is_finite() && fill_px > 0.0,
            "invalid passive fill qty/price"
        );
        if let Some(fee) = actual_fee_usd {
            ensure!(fee.is_finite(), "actual_fee_usd must be finite");
        }
        // Only a fill attributed to the slot's own order consumes its reservation. A fill that
        // matches no tracked order (`None`, e.g. a late fill on an already released order) still
        // moves the position and gets hedged below, but must not shrink the reservation of a
        // different order resting in the same slot: that would understate worst-case exposure.
        let slot = &mut self.slots[side.idx()];
        if let Some(seq) = order_seq
            && slot.status != SlotStatus::Empty
            && slot.order_seq == seq
        {
            slot.remaining_qty = (slot.remaining_qty - fill_qty).max(0.0);
            if slot.remaining_qty <= 1e-12 {
                *slot = MakerSlot::default();
            }
        }

        let prev_pos = self.arc_confirmed_pos;
        self.arc_confirmed_pos += side.sign() * fill_qty;
        if self.cfg.carry_rotation.enabled {
            if prev_pos.abs() <= 1e-9 && self.arc_confirmed_pos.abs() > 1e-9 {
                self.carry_open_since_ms = Some(now_ms);
                self.carry_open_side = Some(side);
            } else if prev_pos.abs() > 1e-9 && self.arc_confirmed_pos.abs() <= 1e-9 {
                let opened = self.carry_open_side.unwrap_or(side);
                if self.cfg.carry_rotation.alternate_sides {
                    self.carry_next_side = opened.opposite();
                }
                self.carry_open_since_ms = None;
                self.carry_open_side = None;
            }
        }
        let notional = fill_qty * fill_px;
        self.arcus_volume_usd += notional;
        self.fees_usd +=
            actual_fee_usd.unwrap_or_else(|| notional * (self.cfg.arcus_maker_fee_bps / 10_000.0));
        self.passive_fills += 1;
        self.apply_fifo_lot(side, fill_qty, fill_px);

        let exec_at_ms = now_ms.saturating_add(self.effective_pre_send_hedge_delay_ms());
        self.enqueue_hedge_with_residual(side.opposite(), fill_qty, exec_at_ms, 0, fill_px)?;
        self.check_risk_breakers();
        Ok(())
    }

    /// Acknowledge a cancel for `side` / `order_seq`.
    /// Releases ONLY the remaining unfilled reservation; if `on_passive_fill` already
    /// filled the slot, this is a safe no-op.
    pub fn on_cancel_ack(
        &mut self,
        now_ms: u64,
        side: OrderSide,
        order_seq: Option<u64>,
    ) -> Result<()> {
        self.check_monotonic_clock(now_ms)?;
        let idx = side.idx();
        let matches = match order_seq {
            Some(seq) => {
                self.slots[idx].status != SlotStatus::Empty && self.slots[idx].order_seq == seq
            }
            None => self.slots[idx].status != SlotStatus::Empty,
        };
        if matches {
            self.slots[idx] = MakerSlot::default();
        }
        Ok(())
    }

    /// Clear both maker slots ONLY after `CancelLease` recovery has verified
    /// `open_orders.is_empty()` and reconciled both venues' positions.
    pub fn reset_maker_slots_after_cancel_all(&mut self) {
        self.slots = [MakerSlot::default(); 2];
    }

    /// Complete an in-flight Lighter-RH IOC taker hedge.
    pub fn on_hedge_complete(
        &mut self,
        now_ms: u64,
        hedge_id: u64,
        filled_qty: f64,
        fill_px: f64,
        failed: bool,
    ) -> Result<()> {
        self.check_monotonic_clock(now_ms)?;
        ensure!(
            filled_qty.is_finite() && filled_qty >= 0.0 && fill_px.is_finite() && fill_px >= 0.0,
            "invalid hedge completion qty/price"
        );
        let Some(h) = self.in_flight_hedge.take() else {
            bail!("on_hedge_complete called with no in_flight_hedge");
        };
        ensure!(
            h.hedge_id == hedge_id,
            "hedge_id mismatch: expected {}, got {hedge_id}",
            h.hedge_id
        );

        let actual_filled = filled_qty.min(h.qty);
        if actual_filled > 1e-12 {
            ensure!(fill_px > 0.0, "positive hedge fill requires fill_px > 0");
            self.rh_confirmed_pos += h.side.sign() * actual_filled;
            let notional = actual_filled * fill_px;
            self.rh_volume_usd += notional;
            let rh_fee = notional * (self.cfg.rh_taker_fee_bps / 10_000.0);
            self.fees_usd += rh_fee;
            self.rh_fees_usd += rh_fee;
            self.fx_drag_usd += notional * (self.cfg.fx_drag_bps / 10_000.0);
            self.apply_fifo_lot(h.side, actual_filled, fill_px);
            self.hedges_completed += 1;
            self.consecutive_hedge_failures = 0;
        } else if failed {
            self.consecutive_hedge_failures = self.consecutive_hedge_failures.saturating_add(1);
            if self.consecutive_hedge_failures >= self.cfg.max_consecutive_hedge_failures {
                self.latch_halt(HaltReason::ConsecutiveHedgeFailures);
            }
        }

        // The unfilled remainder is retried; any part too small to dispatch is carried in the
        // residual rather than dropped (the residual stays in worst-case RH exposure and the
        // net-unhedged breaker).
        let rem_qty = (h.qty - actual_filled).max(0.0);
        if rem_qty > 1e-12 {
            let next_retry = h.retry_attempt.saturating_add(1);
            let signed_total = self.hedge_residual_qty + h.side.sign() * rem_qty;
            let dispatchable = round_qty_down_to_lot(signed_total.abs(), self.cfg.lot_size);
            if dispatchable > 0.0
                && dispatchable + 1e-12 >= self.cfg.min_order_size
                && next_retry > self.cfg.max_orphan_retries
            {
                self.latch_halt(HaltReason::OrphanRetriesExhausted);
                self.hedge_residual_qty = signed_total;
                self.hedge_residual_ref_px = h.ref_maker_px;
            } else {
                let retry_at = now_ms.saturating_add(self.effective_pre_send_hedge_delay_ms());
                if self.enqueue_hedge_with_residual(
                    h.side,
                    rem_qty,
                    retry_at,
                    next_retry,
                    h.ref_maker_px,
                )? > 0.0
                {
                    self.orphan_retries += 1;
                }
            }
        }

        self.check_risk_breakers();
        Ok(())
    }

    pub fn metrics(&self) -> EngineMetricsSnapshot {
        let (_, _, pending_hedge_count, pending_hedge_notional_usd) = self.pending_hedge_exposure();
        let (arc_worst_long, arc_worst_short) = self.arc_worst_case_bounds();
        let (rh_worst_long, rh_worst_short) = self.rh_worst_case_bounds();
        let realized_cash = self.realized_cash_pnl_usd();
        let combined_vol = self.arcus_volume_usd + self.rh_volume_usd;
        EngineMetricsSnapshot {
            last_callback_ms: self.last_callback_ms,
            halted: self.halt_reason.is_some(),
            halt_reason: self.halt_reason,
            arc_confirmed_pos: self.arc_confirmed_pos,
            rh_confirmed_pos: self.rh_confirmed_pos,
            net_unhedged_pos: self.arc_confirmed_pos + self.rh_confirmed_pos,
            hedge_residual_qty: self.hedge_residual_qty,
            arc_worst_long,
            arc_worst_short,
            rh_worst_long,
            rh_worst_short,
            pending_hedge_count,
            pending_hedge_notional_usd,
            arcus_volume_usd: self.arcus_volume_usd,
            rh_volume_usd: self.rh_volume_usd,
            passive_fills: self.passive_fills,
            hedges_dispatched: self.hedges_dispatched,
            hedges_completed: self.hedges_completed,
            orphan_retries: self.orphan_retries,
            consecutive_hedge_failures: self.consecutive_hedge_failures,
            realized_spread_pnl_usd: self.realized_spread_pnl_usd,
            fees_usd: self.fees_usd,
            rh_fees_reconciled: self.rh_fees_reconciled,
            fx_drag_usd: self.fx_drag_usd,
            realized_cash_pnl_usd: realized_cash,
            unrealized_pnl_usd: self.unrealized_pnl_usd(),
            cost_per_m_arcus_usd: if self.arcus_volume_usd > 0.0 {
                (-realized_cash / self.arcus_volume_usd) * 1_000_000.0
            } else {
                0.0
            },
            cost_per_m_combined_usd: if combined_vol > 0.0 {
                (-realized_cash / combined_vol) * 1_000_000.0
            } else {
                0.0
            },
            basis_ewma_bps: self.basis_ewma_bps,
        }
    }
}

/// JSONL event schema for deterministic offline P0 replay (`--replay`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnoverReplayEvent {
    Bbo {
        now_ms: u64,
        arc_bid: f64,
        arc_ask: f64,
        arc_bid_sz: f64,
        arc_ask_sz: f64,
        #[serde(default)]
        arc_recv_ms: Option<u64>,
        rh_bid: f64,
        rh_ask: f64,
        rh_bid_sz: f64,
        rh_ask_sz: f64,
        #[serde(default)]
        rh_recv_ms: Option<u64>,
    },
    ArcusBook {
        now_ms: u64,
        bid: f64,
        ask: f64,
        bid_sz: f64,
        ask_sz: f64,
        #[serde(default)]
        recv_ms: Option<u64>,
    },
    HedgeBook {
        now_ms: u64,
        bid: f64,
        ask: f64,
        bid_sz: f64,
        ask_sz: f64,
        #[serde(default)]
        recv_ms: Option<u64>,
    },
    ArcusTrade {
        now_ms: u64,
        price: f64,
        size: f64,
        #[serde(default)]
        is_buy_aggressor: Option<bool>,
        #[serde(default)]
        side: Option<String>,
    },
    UsdgUsdc {
        now_ms: u64,
        mid: f64,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnoverReplayReport {
    pub symbol: String,
    pub arcus_symbol: String,
    pub events_processed: u64,
    pub ignored_post_cutoff_events: u64,
    pub hedge_delay_ms: u64,
    pub strict_through_prob: f64,
    pub halted: bool,
    pub halt_reason: Option<HaltReason>,
    pub orders_placed: u64,
    pub cancels_sent: u64,
    pub cancel_in_flight_fills: u64,
    pub passive_fills: u64,
    pub hedges_dispatched: u64,
    pub hedges_completed: u64,
    pub orphan_events: u64,
    pub orphan_retries: u64,
    pub depth_clipped_hedges: u64,
    pub stale_hedge_blocks: u64,
    pub terminal_pending_hedges: u32,
    pub arcus_volume_usd: f64,
    pub rh_volume_usd: f64,
    pub combined_volume_usd: f64,
    pub arcus_spread_capture_usd: f64,
    pub arcus_adverse_usd: f64,
    pub rh_hedge_slip_usd: f64,
    pub residual_drain_usd: f64,
    pub realized_only_pnl_usd: f64,
    pub mtm_incl_residual_pnl_usd: f64,
    pub conservation_error_usd: f64,
    pub terminal_residual_notional_usd: f64,
    pub gross_matched_notional_usd: f64,
    pub cost_per_m_arcus_usd: f64,
    pub cost_per_m_combined_usd: f64,
}

#[derive(Debug, Clone, Copy)]
struct SimOrder {
    active: bool,
    side: OrderSide,
    order_seq: u64,
    price: f64,
    remaining_qty: f64,
    queue_ahead: f64,
    active_at_ms: u64,
    cancel_at_ms: Option<u64>,
}

impl Default for SimOrder {
    fn default() -> Self {
        Self {
            active: false,
            side: OrderSide::Buy,
            order_seq: 0,
            price: 0.0,
            remaining_qty: 0.0,
            queue_ahead: 0.0,
            active_at_ms: 0,
            cancel_at_ms: None,
        }
    }
}

/// Deterministic split-mix hash in `[0, 1)` for `strict_through_prob` toxic fill simulation.
#[inline]
fn deterministic_unit_u64(seed: u64) -> f64 {
    let mut x = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    ((x >> 11) as f64) / ((1_u64 << 53) as f64)
}

/// Offline deterministic P0 replay preserving:
/// - pre-install `hedge_delay_ms` (`> 0`),
/// - single-use L1 depth budget on Lighter-RH (`rh_rem_bid_sz`, `rh_rem_ask_sz`),
/// - `submit_rtt_ms` / `cancel_rtt_ms` wire latency,
/// - `on_passive_fill` precedence over cancel-in-flight,
/// - strict `declared_end_ms` cutoff and explicit residual tracking.
pub fn run_deterministic_replay(
    cfg: ArcusRhTurnoverConfig,
    events: &[TurnoverReplayEvent],
    strict_through_prob: f64,
) -> Result<TurnoverReplayReport> {
    ensure!(
        strict_through_prob.is_finite() && (0.0..=1.0).contains(&strict_through_prob),
        "strict_through_prob must be in [0, 1]"
    );

    #[derive(Clone, Copy)]
    struct OpenMakerFill {
        sgn: f64,
        rem_qty: f64,
        a_mid_f: f64,
    }

    struct ReplayCtx {
        cfg: ArcusRhTurnoverConfig,
        engine: ArcusRhTurnoverEngine,
        sim_orders: [SimOrder; 2],
        last_arc_book: Option<VenueBook>,
        last_rh_book: Option<VenueBook>,
        rh_rem_bid_sz: f64,
        rh_rem_ask_sz: f64,
        orders_placed: u64,
        cancels_sent: u64,
        cancel_in_flight_fills: u64,
        orphan_events: u64,
        depth_clipped_hedges: u64,
        stale_hedge_blocks: u64,
        arcus_cash_usd: f64,
        rh_cash_usd: f64,
        arcus_spread_capture_usd: f64,
        arcus_adverse_usd: f64,
        rh_hedge_slip_usd: f64,
        open_fills: Vec<OpenMakerFill>,
    }

    impl ReplayCtx {
        fn process_step(
            &mut self,
            now_ms: u64,
            arc_book: VenueBook,
            rh_book: VenueBook,
            hedges_only: bool,
        ) -> Result<()> {
            let step = if hedges_only {
                self.engine.on_book_hedges_only(now_ms, arc_book, rh_book)?
            } else {
                self.engine.on_book(now_ms, arc_book, rh_book)?
            };
            self.stale_hedge_blocks += u64::from(step.stale_hedge_blocks);
            for act in step.quote_slice().iter().flatten() {
                match *act {
                    QuoteActionKind::PlacePostOnly {
                        side,
                        price,
                        qty,
                        order_seq,
                    } => {
                        self.orders_placed += 1;
                        let queue_l1 = match side {
                            OrderSide::Buy => {
                                if (price - arc_book.bid_px).abs() <= 1e-9 {
                                    arc_book.bid_sz * self.cfg.queue_ahead_fraction
                                } else {
                                    0.0
                                }
                            }
                            OrderSide::Sell => {
                                if (price - arc_book.ask_px).abs() <= 1e-9 {
                                    arc_book.ask_sz * self.cfg.queue_ahead_fraction
                                } else {
                                    0.0
                                }
                            }
                        };
                        self.sim_orders[side.idx()] = SimOrder {
                            active: true,
                            side,
                            order_seq,
                            price,
                            remaining_qty: qty,
                            queue_ahead: queue_l1,
                            active_at_ms: now_ms.saturating_add(self.cfg.submit_rtt_ms),
                            cancel_at_ms: None,
                        };
                    }
                    QuoteActionKind::Cancel { side, order_seq } => {
                        let idx = side.idx();
                        if self.sim_orders[idx].active
                            && self.sim_orders[idx].order_seq == order_seq
                        {
                            self.cancels_sent += 1;
                            self.sim_orders[idx].cancel_at_ms =
                                Some(now_ms.saturating_add(self.cfg.cancel_rtt_ms));
                        }
                    }
                }
            }

            if let Some(dispatch) = step.hedge_dispatch {
                let (avail_sz, exec_px) = match dispatch.side {
                    OrderSide::Buy => (&mut self.rh_rem_ask_sz, rh_book.ask_px),
                    OrderSide::Sell => (&mut self.rh_rem_bid_sz, rh_book.bid_px),
                };
                let marketable = match dispatch.side {
                    OrderSide::Buy => rh_book.ask_px <= dispatch.limit_price + 1e-12,
                    OrderSide::Sell => rh_book.bid_px >= dispatch.limit_price - 1e-12,
                };
                let fillable = if marketable && *avail_sz > 0.0 {
                    round_qty_down_to_lot(dispatch.qty.min(*avail_sz), self.cfg.lot_size)
                } else {
                    0.0
                };
                if fillable < dispatch.qty {
                    self.depth_clipped_hedges += 1;
                    if dispatch.retry_attempt == 0 {
                        self.orphan_events += 1;
                    }
                }
                *avail_sz = (*avail_sz - fillable).max(0.0);
                if fillable > 1e-12 {
                    self.rh_cash_usd -= dispatch.side.sign() * fillable * exec_px;
                    let a_mid_h = arc_book.mid();
                    let mut rem = fillable;
                    let hedge_maker_sgn = dispatch.side.opposite().sign();
                    for f in self.open_fills.iter_mut() {
                        if rem <= 1e-12 {
                            break;
                        }
                        if f.rem_qty > 1e-12 && (f.sgn - hedge_maker_sgn).abs() < 1e-9 {
                            let m = rem.min(f.rem_qty);
                            self.arcus_adverse_usd += f.sgn * m * (a_mid_h - f.a_mid_f);
                            self.rh_hedge_slip_usd += f.sgn * m * (exec_px - a_mid_h);
                            f.rem_qty -= m;
                            rem -= m;
                        }
                    }
                }
                let failed = fillable <= 1e-12;
                self.engine.on_hedge_complete(
                    now_ms,
                    dispatch.hedge_id,
                    fillable,
                    if fillable > 0.0 { exec_px } else { 0.0 },
                    failed,
                )?;
            }
            Ok(())
        }

        fn check_strict_through(
            &mut self,
            ev_idx: usize,
            now_ms: u64,
            arc_book: VenueBook,
            strict_through_prob: f64,
        ) -> Result<()> {
            if strict_through_prob <= 0.0 {
                return Ok(());
            }
            for idx in [0_usize, 1_usize] {
                let ord = self.sim_orders[idx];
                if !ord.active || now_ms < ord.active_at_ms {
                    continue;
                }
                let touched_through = match ord.side {
                    OrderSide::Buy => arc_book.ask_px < ord.price - 1e-12,
                    OrderSide::Sell => arc_book.bid_px > ord.price + 1e-12,
                };
                if touched_through {
                    let u = deterministic_unit_u64(
                        (ev_idx as u64)
                            .wrapping_mul(131)
                            .wrapping_add(ord.order_seq),
                    );
                    if u < strict_through_prob {
                        let fill_qty = ord.remaining_qty;
                        let fill_px = ord.price;
                        let seq = ord.order_seq;
                        if ord.cancel_at_ms.is_some() {
                            self.cancel_in_flight_fills += 1;
                        }
                        self.sim_orders[idx] = SimOrder::default();
                        self.arcus_cash_usd -= ord.side.sign() * fill_qty * fill_px;
                        let a_mid_f = arc_book.mid();
                        self.arcus_spread_capture_usd +=
                            ord.side.sign() * fill_qty * (a_mid_f - fill_px);
                        self.open_fills.push(OpenMakerFill {
                            sgn: ord.side.sign(),
                            rem_qty: fill_qty,
                            a_mid_f,
                        });
                        self.engine.on_passive_fill(
                            now_ms,
                            ord.side,
                            Some(seq),
                            fill_qty,
                            fill_px,
                        )?;
                    }
                }
            }
            Ok(())
        }
    }

    let engine = ArcusRhTurnoverEngine::new(cfg.clone())?;
    let mut ctx = ReplayCtx {
        cfg,
        engine,
        sim_orders: [SimOrder::default(); 2],
        last_arc_book: None,
        last_rh_book: None,
        rh_rem_bid_sz: 0.0,
        rh_rem_ask_sz: 0.0,
        orders_placed: 0,
        cancels_sent: 0,
        cancel_in_flight_fills: 0,
        orphan_events: 0,
        depth_clipped_hedges: 0,
        stale_hedge_blocks: 0,
        arcus_cash_usd: 0.0,
        rh_cash_usd: 0.0,
        arcus_spread_capture_usd: 0.0,
        arcus_adverse_usd: 0.0,
        rh_hedge_slip_usd: 0.0,
        open_fills: Vec::new(),
    };

    let mut events_processed = 0_u64;
    let mut ignored_post_cutoff_events = 0_u64;

    for (ev_idx, ev) in events.iter().enumerate() {
        let now_ms = match ev {
            TurnoverReplayEvent::Bbo { now_ms, .. }
            | TurnoverReplayEvent::ArcusBook { now_ms, .. }
            | TurnoverReplayEvent::HedgeBook { now_ms, .. }
            | TurnoverReplayEvent::ArcusTrade { now_ms, .. }
            | TurnoverReplayEvent::UsdgUsdc { now_ms, .. } => *now_ms,
        };
        if let Some(end_ms) = ctx.cfg.declared_end_ms
            && now_ms > end_ms
        {
            ignored_post_cutoff_events += 1;
            continue;
        }
        events_processed += 1;

        for (idx, side) in [(0_usize, OrderSide::Buy), (1_usize, OrderSide::Sell)] {
            if ctx.sim_orders[idx].active
                && let Some(cancel_at) = ctx.sim_orders[idx].cancel_at_ms
                && now_ms >= cancel_at
            {
                let seq = ctx.sim_orders[idx].order_seq;
                ctx.sim_orders[idx] = SimOrder::default();
                ctx.engine.on_cancel_ack(now_ms, side, Some(seq))?;
            }
        }

        match ev {
            TurnoverReplayEvent::UsdgUsdc { now_ms, mid } => {
                ctx.engine.on_usdg_usdc_peg(*now_ms, *mid)?;
            }
            TurnoverReplayEvent::ArcusBook {
                now_ms,
                bid,
                ask,
                bid_sz,
                ask_sz,
                recv_ms,
            } => {
                // Pre-install hedge processing against existing RH book before installing new Arcus book.
                if let (Some(prev_arc), Some(prev_rh)) = (ctx.last_arc_book, ctx.last_rh_book) {
                    ctx.process_step(*now_ms, prev_arc, prev_rh, true)?;
                }
                let arc_book = VenueBook {
                    bid_px: *bid,
                    ask_px: *ask,
                    bid_sz: *bid_sz,
                    ask_sz: *ask_sz,
                    source_ms: recv_ms.unwrap_or(*now_ms),
                    receipt_ms: recv_ms.unwrap_or(*now_ms),
                };
                ctx.last_arc_book = Some(arc_book);
                ctx.check_strict_through(ev_idx, *now_ms, arc_book, strict_through_prob)?;
                if let Some(rh_book) = ctx.last_rh_book {
                    ctx.process_step(*now_ms, arc_book, rh_book, false)?;
                }
            }
            TurnoverReplayEvent::HedgeBook {
                now_ms,
                bid,
                ask,
                bid_sz,
                ask_sz,
                recv_ms,
            } => {
                // Pre-install hedge processing BEFORE installing the new HedgeBook touch (P0 causal gate).
                if let (Some(prev_arc), Some(prev_rh)) = (ctx.last_arc_book, ctx.last_rh_book) {
                    ctx.process_step(*now_ms, prev_arc, prev_rh, true)?;
                }
                let rh_book = VenueBook {
                    bid_px: *bid,
                    ask_px: *ask,
                    bid_sz: *bid_sz,
                    ask_sz: *ask_sz,
                    source_ms: recv_ms.unwrap_or(*now_ms),
                    receipt_ms: recv_ms.unwrap_or(*now_ms),
                };
                ctx.last_rh_book = Some(rh_book);
                ctx.rh_rem_bid_sz = (*bid_sz * ctx.cfg.max_l1_depth_fraction).max(0.0);
                ctx.rh_rem_ask_sz = (*ask_sz * ctx.cfg.max_l1_depth_fraction).max(0.0);
                if let Some(arc_book) = ctx.last_arc_book {
                    ctx.process_step(*now_ms, arc_book, rh_book, false)?;
                }
            }
            TurnoverReplayEvent::Bbo {
                now_ms,
                arc_bid,
                arc_ask,
                arc_bid_sz,
                arc_ask_sz,
                arc_recv_ms,
                rh_bid,
                rh_ask,
                rh_bid_sz,
                rh_ask_sz,
                rh_recv_ms,
            } => {
                let arc_book = VenueBook {
                    bid_px: *arc_bid,
                    ask_px: *arc_ask,
                    bid_sz: *arc_bid_sz,
                    ask_sz: *arc_ask_sz,
                    source_ms: arc_recv_ms.unwrap_or(*now_ms),
                    receipt_ms: arc_recv_ms.unwrap_or(*now_ms),
                };
                let rh_book = VenueBook {
                    bid_px: *rh_bid,
                    ask_px: *rh_ask,
                    bid_sz: *rh_bid_sz,
                    ask_sz: *rh_ask_sz,
                    source_ms: rh_recv_ms.unwrap_or(*now_ms),
                    receipt_ms: rh_recv_ms.unwrap_or(*now_ms),
                };
                ctx.last_arc_book = Some(arc_book);
                ctx.last_rh_book = Some(rh_book);
                ctx.rh_rem_bid_sz = (*rh_bid_sz * ctx.cfg.max_l1_depth_fraction).max(0.0);
                ctx.rh_rem_ask_sz = (*rh_ask_sz * ctx.cfg.max_l1_depth_fraction).max(0.0);
                ctx.check_strict_through(ev_idx, *now_ms, arc_book, strict_through_prob)?;
                ctx.process_step(*now_ms, arc_book, rh_book, false)?;
            }
            TurnoverReplayEvent::ArcusTrade {
                now_ms,
                price,
                size,
                is_buy_aggressor,
                side,
            } => {
                let is_buy = match (is_buy_aggressor, side.as_deref()) {
                    (Some(b), _) => *b,
                    (None, Some(s)) => s.eq_ignore_ascii_case("buy"),
                    (None, None) => bail!("arcus_trade requires is_buy_aggressor or side"),
                };
                if let (Some(arc_b), Some(rh_b)) = (ctx.last_arc_book, ctx.last_rh_book) {
                    ctx.process_step(*now_ms, arc_b, rh_b, true)?;
                }
                let hit_side = if is_buy {
                    OrderSide::Sell
                } else {
                    OrderSide::Buy
                };
                let idx = hit_side.idx();
                let mut ord = ctx.sim_orders[idx];
                if ord.active && *now_ms >= ord.active_at_ms && *size > 0.0 {
                    let crosses_or_touches = match hit_side {
                        OrderSide::Buy => *price <= ord.price + 1e-12,
                        OrderSide::Sell => *price >= ord.price - 1e-12,
                    };
                    if crosses_or_touches {
                        let strict_through = match hit_side {
                            OrderSide::Buy => *price < ord.price - 1e-12,
                            OrderSide::Sell => *price > ord.price + 1e-12,
                        };
                        let mut avail_print = *size;
                        if !strict_through && ord.queue_ahead > 0.0 {
                            let consumed_q = avail_print.min(ord.queue_ahead);
                            ord.queue_ahead -= consumed_q;
                            avail_print -= consumed_q;
                        }
                        let fill_qty = round_qty_down_to_lot(
                            avail_print.min(ord.remaining_qty),
                            ctx.cfg.lot_size,
                        );
                        if fill_qty >= ctx.cfg.min_order_size {
                            if ord.cancel_at_ms.is_some() {
                                ctx.cancel_in_flight_fills += 1;
                            }
                            ord.remaining_qty -= fill_qty;
                            let fill_px = ord.price;
                            let seq = ord.order_seq;
                            if ord.remaining_qty <= 1e-12 {
                                ctx.sim_orders[idx] = SimOrder::default();
                            } else {
                                ctx.sim_orders[idx] = ord;
                            }
                            ctx.arcus_cash_usd -= hit_side.sign() * fill_qty * fill_px;
                            let a_mid_f = ctx.last_arc_book.map_or(fill_px, |b| b.mid());
                            ctx.arcus_spread_capture_usd +=
                                hit_side.sign() * fill_qty * (a_mid_f - fill_px);
                            ctx.open_fills.push(OpenMakerFill {
                                sgn: hit_side.sign(),
                                rem_qty: fill_qty,
                                a_mid_f,
                            });
                            ctx.engine.on_passive_fill(
                                *now_ms,
                                hit_side,
                                Some(seq),
                                fill_qty,
                                fill_px,
                            )?;
                        } else {
                            ctx.sim_orders[idx] = ord;
                        }
                    }
                }
            }
        }
    }

    let m = ctx.engine.metrics();
    let a_mid_end = ctx.last_arc_book.map(|b| b.mid()).unwrap_or(0.0);
    let rh_mid_end = ctx.last_rh_book.map(|b| b.mid()).unwrap_or(a_mid_end);
    for f in &ctx.open_fills {
        if f.rem_qty > 1e-12 {
            ctx.arcus_adverse_usd += f.sgn * f.rem_qty * (a_mid_end - f.a_mid_f);
        }
    }
    let residual_drain_usd = (-m.rh_confirmed_pos) * (a_mid_end - rh_mid_end);
    let net_from_cash = ctx.arcus_cash_usd
        + ctx.rh_cash_usd
        + m.arc_confirmed_pos * a_mid_end
        + m.rh_confirmed_pos * rh_mid_end
        - m.fees_usd
        - m.fx_drag_usd;
    let net_from_decomp = ctx.arcus_spread_capture_usd
        + ctx.arcus_adverse_usd
        + ctx.rh_hedge_slip_usd
        + residual_drain_usd
        - m.fees_usd
        - m.fx_drag_usd;
    let conservation_error_usd = (net_from_cash - net_from_decomp).abs();

    let terminal_residual_notional_usd = m.net_unhedged_pos.abs() * a_mid_end;
    let gross_matched_notional_usd =
        m.arc_confirmed_pos.abs().min(m.rh_confirmed_pos.abs()) * a_mid_end;
    let combined_volume_usd = m.arcus_volume_usd + m.rh_volume_usd;
    let hedge_delay_ms = ctx.cfg.effective_replay_hedge_delay_ms();

    Ok(TurnoverReplayReport {
        symbol: ctx.cfg.symbol,
        arcus_symbol: ctx.cfg.arcus_symbol,
        events_processed,
        ignored_post_cutoff_events,
        hedge_delay_ms,
        strict_through_prob,
        halted: m.halted,
        halt_reason: m.halt_reason,
        orders_placed: ctx.orders_placed,
        cancels_sent: ctx.cancels_sent,
        cancel_in_flight_fills: ctx.cancel_in_flight_fills,
        passive_fills: m.passive_fills,
        hedges_dispatched: m.hedges_dispatched,
        hedges_completed: m.hedges_completed,
        orphan_events: ctx.orphan_events,
        orphan_retries: m.orphan_retries,
        depth_clipped_hedges: ctx.depth_clipped_hedges,
        stale_hedge_blocks: ctx.stale_hedge_blocks,
        terminal_pending_hedges: m.pending_hedge_count,
        arcus_volume_usd: m.arcus_volume_usd,
        rh_volume_usd: m.rh_volume_usd,
        combined_volume_usd,
        arcus_spread_capture_usd: ctx.arcus_spread_capture_usd,
        arcus_adverse_usd: ctx.arcus_adverse_usd,
        rh_hedge_slip_usd: ctx.rh_hedge_slip_usd,
        residual_drain_usd,
        realized_only_pnl_usd: m.realized_cash_pnl_usd,
        mtm_incl_residual_pnl_usd: net_from_cash,
        conservation_error_usd,
        terminal_residual_notional_usd,
        gross_matched_notional_usd,
        cost_per_m_arcus_usd: m.cost_per_m_arcus_usd,
        cost_per_m_combined_usd: m.cost_per_m_combined_usd,
    })
}

/// Format Arcus `clientId` as fixed 19-byte ASCII `a-{epoch:04x}-{seq:012x}` (within 1..=36 ASCII).
pub fn format_arcus_client_id(session_epoch: u16, order_seq: u64) -> Result<String> {
    ensure!(
        order_seq <= 0xFFFF_FFFF_FFFF,
        "order_seq ({order_seq}) exceeds 48-bit 12-hex-digit clientId range"
    );
    Ok(format!("a-{session_epoch:04x}-{order_seq:012x}"))
}

// Note: `IpReadBucketGuard`, `LighterStandardBudget`, and `ArcusThreePoolBudget` live in `crate::order_budget`.

/// Explicit Arcus maker order lifecycle states (splitting gateway `202` from resting `Open`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MakerOrderState {
    PendingCreate,
    GatewayAccepted202,
    Open,
    PendingCancel,
}

#[derive(Debug, Clone)]
pub struct TrackedMakerOrder {
    pub order_seq: u64,
    pub side: OrderSide,
    pub client_id: String,
    pub intent_id: String,
    pub order_id: Option<String>,
    pub state: MakerOrderState,
    pub price: f64,
    pub original_qty: f64,
    pub remaining_qty: f64,
    pub was_ever_open: bool,
    pub created_at_ms: u64,
    pub cancel_requested_at_ms: Option<u64>,
    pub terminal_status: Option<String>,
    pub reconcile_attempts: u32,
    pub next_reconcile_at_ms: u64,
    /// When the venue first reported more cumulative filled quantity than has been applied
    /// locally. `Some(0)` asks for immediate reconciliation.
    pub venue_filled_at_ms: Option<u64>,
    /// Highest cumulative filled quantity the venue has reported for this order.
    pub venue_filled_qty: f64,
    /// Complete `/v1/fills` backfill rounds that still left `venue_filled_qty` unapplied.
    pub unapplied_fill_attempts: u32,
    /// Reconcile rounds without authoritative evidence of this order's state (see
    /// `MAX_UNRESOLVED_EVIDENCE_ROUNDS`).
    pub unresolved_evidence_rounds: u32,
    /// When reconciliation of this order was first deferred because the IP budget could not
    /// fund a round with a complete fills backfill. Cleared by any funded round.
    pub budget_deferred_since_ms: Option<u64>,
}

/// Relative tolerance for comparing venue-reported and locally applied fill quantities.
/// Both come from the same decimal strings, so only `f64` rounding separates them.
const FILL_QTY_REL_TOLERANCE: f64 = 1e-9;

impl TrackedMakerOrder {
    /// Quantity filled according to locally applied fills.
    pub fn applied_fill_qty(&self) -> f64 {
        (self.original_qty - self.remaining_qty).max(0.0)
    }

    /// Venue-reported filled quantity that no applied fill accounts for yet.
    pub fn unapplied_venue_fill_qty(&self) -> f64 {
        (self.venue_filled_qty - self.applied_fill_qty()).max(0.0)
    }

    /// Whether the venue reports fills that have not been applied. Releasing such an order
    /// would drop the reservation for exposure the engine has not seen or hedged.
    pub fn has_unapplied_venue_fill(&self) -> bool {
        self.unapplied_venue_fill_qty() > self.original_qty.abs() * FILL_QTY_REL_TOLERANCE
    }

    /// Record venue terminal evidence. `venue_filled_qty: None` counts as fully filled for
    /// `FILLED` and adds nothing otherwise. Reported quantities only ratchet upward. When fills
    /// are left unapplied, the order is scheduled for REST reconciliation (`now_ms == 0`
    /// means immediately) unless a fills-lag retry is already scheduled.
    fn record_venue_terminal(&mut self, status: &str, venue_filled_qty: Option<f64>, now_ms: u64) {
        let reported = match venue_filled_qty {
            Some(qty) if qty.is_finite() => qty.clamp(0.0, self.original_qty),
            _ if status.eq_ignore_ascii_case("filled") => self.original_qty,
            _ => 0.0,
        };
        self.was_ever_open = true;
        self.terminal_status = Some(status.to_ascii_lowercase());
        self.venue_filled_qty = self.venue_filled_qty.max(reported);
        if self.has_unapplied_venue_fill() {
            self.venue_filled_at_ms =
                Some(self.venue_filled_at_ms.map_or(now_ms, |p| p.min(now_ms)));
            if now_ms == 0 && self.unapplied_fill_attempts == 0 {
                self.next_reconcile_at_ms = 0;
            }
        }
    }
}

/// Whether an Arcus order `status` is terminal. `MODIFY_CANCELED` is excluded by the caller
/// through `cancelReason`, because a modify re-places the order.
///
/// Source: the `order-status` enum of `GET /v1/order/{orderId}` and `GET /v1/orders`
/// (<https://docs.arcus.xyz/api-reference/public/get-order-status.md>). Arcus names `FILLED`,
/// `CANCELED`, and `REJECTED` as the terminal states that free a `clientId`; `MARGIN_CANCELED`
/// and the TPSL cancel variants are recorded as `CANCELED`, and `LIQUIDATED` / `ADL` close an
/// order through a forced-closure flow (`GET /v1/orders` `status` filter). `EXPIRED` is a
/// rejection reason reported as `REJECTED`, not a status, and `ERROR` has no documented
/// lifecycle meaning, so neither is terminal: see [`is_known_intermediate_order_status`].
pub fn is_terminal_order_status(status: &str) -> bool {
    matches!(
        status.to_ascii_uppercase().as_str(),
        "FILLED"
            | "CANCELED"
            | "MARGIN_CANCELED"
            | "TPSL_CANCELED"
            | "REJECTED"
            | "LIQUIDATED"
            | "ADL"
    )
}

/// Documented non-terminal Arcus statuses other than the resting ones (`OPEN`, ...): the order
/// exists but is in flight. Any status outside the documented enum (including `ERROR`, whose
/// meaning is undocumented) is neither terminal nor known; reconciliation keeps the reservation
/// and fails closed if it persists.
pub fn is_known_intermediate_order_status(status: &str) -> bool {
    matches!(
        status.to_ascii_uppercase().as_str(),
        "PENDING"
            | "UNTRIGGERED"
            | "TPSL_PLACED"
            | "TPSL_TRIGGERED"
            | "ACK"
            | "CANCEL_ACKNOWLEDGED"
            | "CANCEL_ALL_ACKNOWLEDGED"
            | "CANCEL_PENDING"
    )
}

/// Reconcile rounds an order may spend without authoritative evidence (absent from
/// `/v1/openOrders`, not found by `/v1/order/{id}` or `/v1/orders`, or reported with an
/// undocumented status) before the canary fails closed. With the `2 s .. 60 s` backoff this is
/// about one minute.
pub const MAX_UNRESOLVED_EVIDENCE_ROUNDS: u32 = 6;

/// Classified response to a cancel RPC.
///
/// No variant releases an order. Arcus documents both the `200` and the `202` cancel bodies
/// as request acknowledgements and puts definitive state on the `orders` WebSocket channel,
/// so release waits for a WS terminal update or `/v1/order/{id}` plus fill evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelRpcOutcome {
    /// `200` body with a definitive status (`CANCELED` / `FILLED` / `REJECTED`). Arcus marks
    /// this enrichment as best-effort, so it is fill evidence only, never release evidence.
    GatewayTerminal {
        status: String,
    },
    Accepted202,
    OrderNotFound,
    RateLimited {
        retry_after_ms: Option<u64>,
        message: String,
    },
    Uncertain {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct VenueOrderSnapshot {
    pub order_id: String,
    pub client_id: Option<String>,
    pub status: String,
    pub remaining_qty: f64,
    /// Cumulative filled quantity, `originalSize − remainingSize` per the Arcus order schema.
    /// `None` when the venue values could not be parsed.
    pub filled_qty: Option<f64>,
}

impl VenueOrderSnapshot {
    pub fn is_open(&self) -> bool {
        matches!(
            self.status.to_ascii_uppercase().as_str(),
            "OPEN" | "PARTIALLY_FILLED" | "PENDING" | "NEW"
        )
    }

    pub fn is_terminal(&self) -> bool {
        is_terminal_order_status(&self.status)
    }
}

/// Result of the `/v1/order/{id}` lookup made for one reconcile round.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DirectLookup<'a> {
    /// Not asked (no `order_id` yet, or no IP read budget).
    Skipped,
    /// Asked; the venue has no record of the order.
    NotFound,
    /// Asked; the venue returned the order.
    Found(&'a VenueOrderSnapshot),
}

/// Result of the `/v1/orders` (order history) lookup for an order with no other evidence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HistoryLookup<'a> {
    /// History has no row for this `clientId` / `orderId` in the requested window.
    NotFound,
    /// History returned the order's row.
    Found(&'a VenueOrderSnapshot),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReconcileOrderAction {
    NoChange,
    NeedsCancelRetry,
    /// The order is terminal or gone. It is released only after a complete fills backfill
    /// has applied every fill the venue reported (`ArcusMakerOms::on_venue_terminal`).
    /// `venue_filled_qty` is `None` when the evidence (absence from the venue) carries no
    /// fill quantity.
    Terminal {
        status: String,
        venue_filled_qty: Option<f64>,
    },
    /// Absent from `/v1/openOrders` with no terminal evidence: `/v1/order/{id}` had no record,
    /// or there is no `order_id` to ask. Absence is not terminal evidence, so the caller must
    /// look the order up in `/v1/orders` by `clientId` / `orderId` (`evaluate_history`).
    NeedsHistoryLookup,
    /// No authoritative evidence this round (history had no row, or an undocumented status).
    /// The reservation is kept; the caller counts it with `record_unresolved_round` and fails
    /// closed at `MAX_UNRESOLVED_EVIDENCE_ROUNDS`.
    Unresolved {
        reason: String,
    },
}

/// Significant decimal digits kept when an `f64` crosses into `UnifiedOms` `Decimal`s.
///
/// Prices and sizes reach the tracker as `f64` parsed from venue decimal strings or built as
/// `lots * lot_size` (`3.0 * 0.01 == 0.030000000000000002`). Every decimal with at most 15
/// significant digits survives an `f64` round trip, so rounding to 15 digits recovers the
/// venue decimal exactly. An exact binary expansion (`Decimal::from_f64_retain` alone) would
/// keep the `2e-18` error and make `UnifiedOms` see an unfilled remainder that the venue does
/// not have.
const F64_BOUNDARY_SIG_DIGITS: u32 = 15;

/// Convert an adapter-boundary `f64` to `Decimal`, rounded to [`F64_BOUNDARY_SIG_DIGITS`].
/// Returns `None` for NaN and infinities (and for magnitudes `Decimal` cannot hold), so no
/// non-finite value ever reaches `UnifiedOms`.
pub fn maker_oms_decimal_from_f64(value: f64) -> Option<Decimal> {
    if !value.is_finite() {
        return None;
    }
    Decimal::from_f64_retain(value)?
        .round_sf(F64_BOUNDARY_SIG_DIGITS)
        .map(|d| d.normalize())
}

/// Venue of every order this tracker holds.
const MAKER_OMS_VENUE: VenueId = VenueId::ARCUS;

/// Market scope of the `UnifiedOms` inside [`ArcusMakerOms`]. The tracker serves one Arcus
/// market and its caller filters events to that market before calling it, so a single fixed
/// scope keeps orders and fills in the same `(venue, market)` key. It is not the venue
/// `marketId`, which the tracker never sees.
const MAKER_OMS_MARKET: VenueMarketId = VenueMarketId(0);

fn oms_side(side: OrderSide) -> OmsSide {
    match side {
        OrderSide::Buy => OmsSide::Buy,
        OrderSide::Sell => OmsSide::Sell,
    }
}

/// Lifecycle state of a live `UnifiedOms` order as a [`MakerOrderState`].
///
/// `UnifiedOms` moves an order to `PartiallyFilled` on its first fill, while the maker
/// tracker keeps the venue-acknowledgement state (`PendingCreate`, `GatewayAccepted202`,
/// `Open`) because a fill before `OPEN` does not prove the order rests. The venue flags
/// recover that state. Returns `None` for a terminal order.
fn maker_state_of(order: &OmsOrder) -> Option<MakerOrderState> {
    match order.state {
        OmsOrderState::PendingCancel => Some(MakerOrderState::PendingCancel),
        OmsOrderState::PendingCreate => Some(MakerOrderState::PendingCreate),
        OmsOrderState::GatewayAccepted202 => Some(MakerOrderState::GatewayAccepted202),
        OmsOrderState::Open | OmsOrderState::PartiallyFilled | OmsOrderState::PendingModify => {
            Some(if order.exchange_open_seen {
                MakerOrderState::Open
            } else if order.gateway_ack_seen {
                MakerOrderState::GatewayAccepted202
            } else {
                MakerOrderState::PendingCreate
            })
        }
        OmsOrderState::CancelledLocally
        | OmsOrderState::Filled
        | OmsOrderState::Canceled
        | OmsOrderState::Rejected => None,
    }
}

/// Whether a `UnifiedOms` order holds no reservation: terminal, nothing reserved, and no fill
/// coverage pending.
fn oms_order_released(order: &OmsOrder) -> bool {
    order.state.is_terminal()
        && order.reserved_qty.is_zero()
        && order.pending_fill_coverage.is_none()
}

/// Arcus maker-order tracker. No maker slot or journal intent is released before
/// authoritative terminal confirmation (a WS terminal update, or `/v1/order/{id}` /
/// `/v1/orders` plus a complete `/v1/fills` backfill).
///
/// Lifecycle state, the worst-case reservation, and fill dedup live in a [`UnifiedOms`]. The
/// tracker adds the Arcus reconcile metadata `UnifiedOms` has no notion of (backoff, budget
/// deferral, unresolved-evidence and fills-lag counters, history lookups) and resolves order
/// identity (`find_seq`) so the engine and the tracker always match a fill to the same slot.
///
/// Release requires both rules to agree, so the stricter one wins:
/// - the tracker rule: fully filled, or venue-terminal with every venue-reported fill applied;
/// - `UnifiedOms`: the order is retired, or its applied fills cover the venue total.
///
/// A non-`FILLED` terminal without a fill quantity is not release evidence: the order keeps
/// its slot, is due for REST reconciliation, and is released once a lookup reports the total
/// (or it fails closed through `record_unapplied_terminal_fill`). The pre-`UnifiedOms`
/// tracker released it at once, counting the unknown total as zero.
///
/// Venue terminal evidence stays in the tracker until release. `UnifiedOms` would cut an
/// order's reservation to its uncovered fill quantity on terminal evidence; the tracker keeps
/// the full slot until the venue-reported fills are applied, so the terminal is pushed into
/// `UnifiedOms` only at release.
/// Result of resolving an Arcus `(client_id, order_id)` pair independently across tracked orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderIdentityLookup {
    /// Both present identifiers (or the single provided identifier) resolve unambiguously to one
    /// tracked order sequence, and `order_id` is not bound in `UnifiedOms` to a different order.
    Matched(u64),
    /// Neither `client_id` nor `order_id` matched a tracked order.
    NotFound,
    /// `client_id` and `order_id` resolved to different tracked orders (or two tracked orders
    /// share `order_id`). Callers must refuse to mutate/release either slot and flag both for
    /// explicit reconciliation.
    Conflict { by_client_id: u64, by_order_id: u64 },
    /// One identifier resolved to a live tracked order while the other names a different (e.g.
    /// retired or unknown) order. Callers must refuse to mutate/release `by_client_id` and flag
    /// it for explicit reconciliation.
    RetiredConflict { by_client_id: u64 },
}

#[derive(Debug, Default)]
pub struct ArcusMakerOms {
    orders: BTreeMap<u64, TrackedMakerOrder>,
    oms: UnifiedOms,
    /// Tracked orders `UnifiedOms` refused at submit (invalid price or size, or a reused
    /// client id). They keep their slot and are released only by `drain_all` / `remove`.
    unsynced: BTreeSet<u64>,
    /// Tracked orders whose venue-reported cumulative fill is known: a finite quantity was
    /// reported, or the status was `FILLED`. A terminal order outside this set has no fill
    /// total, so it is never released as terminal-and-accounted (see `release_if_oms_covered`).
    fill_total_known: BTreeSet<u64>,
    /// Tracked orders flagged for explicit REST reconciliation due to a cross-order
    /// `(client_id, order_id)` conflict. The value is the earliest `now_ms` when reconciliation
    /// is due (`0` immediately upon conflict; updated on backoff/budget deferral without mutating
    /// `TrackedMakerOrder::next_reconcile_at_ms`).
    reconcile_conflicts: BTreeMap<u64, u64>,
    /// Counter for trade keys of fills reported without a trade id (`on_fill_observed`).
    local_fill_keys: u64,
}

impl ArcusMakerOms {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.orders.is_empty()
    }

    pub fn len(&self) -> usize {
        self.orders.len()
    }

    pub fn get(&self, order_seq: u64) -> Option<&TrackedMakerOrder> {
        self.orders.get(&order_seq)
    }

    pub fn pending_cancel_seqs(&self) -> Vec<u64> {
        self.orders
            .values()
            .filter(|o| o.state == MakerOrderState::PendingCancel)
            .map(|o| o.order_seq)
            .collect()
    }

    pub fn has_pending_cancels(&self) -> bool {
        self.orders
            .values()
            .any(|o| o.state == MakerOrderState::PendingCancel)
    }

    pub fn all_orders(&self) -> impl Iterator<Item = &TrackedMakerOrder> {
        self.orders.values()
    }

    /// Worst-case quantity `UnifiedOms` reserves for a tracked order. `None` when the order
    /// is not tracked or `UnifiedOms` refused it at submit.
    pub fn reserved_qty(&self, order_seq: u64) -> Option<Decimal> {
        if self.unsynced.contains(&order_seq) {
            return None;
        }
        let ord = self.orders.get(&order_seq)?;
        self.oms
            .get_by_client_id(&ord.client_id)
            .map(|o| o.reserved_qty)
    }

    /// Total worst-case quantity reserved in `UnifiedOms`, including orders the tracker no
    /// longer holds but `UnifiedOms` still reserves (see `on_place_submit`).
    pub fn total_reserved_qty(&self) -> Decimal {
        self.oms.total_reserved_qty(Some(MAKER_OMS_MARKET), None)
    }

    pub fn on_place_submit(&mut self, sub: MakerPlaceSubmit) {
        // `UnifiedOms` refuses a non-positive or non-finite price or size and a reused client
        // id. The order is tracked either way (the caller is about to send it), but such an
        // order is never released automatically. Replacing a tracked `order_seq` (the engine
        // never reuses one) leaves the earlier order reserved in `UnifiedOms`.
        let order_seq = sub.order_seq;
        let accepted = match (
            maker_oms_decimal_from_f64(sub.price),
            maker_oms_decimal_from_f64(sub.qty),
        ) {
            (Some(px), Some(sz)) => self
                .oms
                .submit_create(OmsCreateRequest {
                    client_id: sub.client_id.clone(),
                    venue_id: MAKER_OMS_VENUE,
                    market_id: MAKER_OMS_MARKET,
                    side: oms_side(sub.side),
                    time_in_force: OmsTimeInForce::Alo,
                    reduce_only: false,
                    price: px,
                    qty: sz,
                    trace: LatencyTrace::default(),
                })
                .is_ok(),
            _ => false,
        };
        if accepted {
            self.unsynced.remove(&order_seq);
        } else {
            self.unsynced.insert(order_seq);
        }
        self.orders.insert(
            order_seq,
            TrackedMakerOrder {
                order_seq,
                side: sub.side,
                client_id: sub.client_id,
                intent_id: sub.intent_id,
                order_id: None,
                state: MakerOrderState::PendingCreate,
                price: sub.price,
                original_qty: sub.qty,
                remaining_qty: sub.qty,
                was_ever_open: false,
                created_at_ms: sub.now_ms,
                cancel_requested_at_ms: None,
                terminal_status: None,
                reconcile_attempts: 0,
                next_reconcile_at_ms: 0,
                venue_filled_at_ms: None,
                venue_filled_qty: 0.0,
                unapplied_fill_attempts: 0,
                unresolved_evidence_rounds: 0,
                budget_deferred_since_ms: None,
            },
        );
        self.sync_state(order_seq);
    }

    fn oms_order(&self, order_seq: u64) -> Option<&OmsOrder> {
        if self.unsynced.contains(&order_seq) {
            return None;
        }
        let ord = self.orders.get(&order_seq)?;
        self.oms.get_by_client_id(&ord.client_id)
    }

    /// Client id of a tracked order that `UnifiedOms` accepted at submit.
    fn synced_client_id(&self, order_seq: u64) -> Option<String> {
        if self.unsynced.contains(&order_seq) {
            return None;
        }
        self.orders.get(&order_seq).map(|o| o.client_id.clone())
    }

    /// `order_id` if `UnifiedOms` may bind it to `client_id`: non-empty and not already bound
    /// to another order. The tracker resolves identity itself (`find_seq`), so a refused
    /// binding only keeps the `UnifiedOms` index unambiguous.
    fn bindable_order_id<'a>(&self, client_id: &str, order_id: Option<&'a str>) -> Option<&'a str> {
        order_id.filter(|oid| {
            !oid.is_empty()
                && self
                    .oms
                    .get_by_order_id(MAKER_OMS_VENUE, oid)
                    .is_none_or(|o| o.client_id == client_id)
        })
    }

    /// Whether a non-empty `order_id` conflicts with another live tracked order or with a live
    /// or retired order bound in `UnifiedOms` to a different `client_id`.
    fn has_order_id_conflict(
        &self,
        order_seq: u64,
        client_id: &str,
        order_id: Option<&str>,
    ) -> bool {
        let Some(oid) = order_id.filter(|s| !s.is_empty()) else {
            return false;
        };
        self.bindable_order_id(client_id, Some(oid)).is_none()
            || self
                .orders
                .iter()
                .any(|(&s, o)| s != order_seq && o.order_id.as_deref() == Some(oid))
    }

    /// Whether `order_seq` has venue terminal evidence but no venue-reported fill total, so it
    /// is held for reconciliation (see the type docs).
    pub fn fill_total_unknown(&self, order_seq: u64) -> bool {
        self.orders.get(&order_seq).is_some_and(|o| {
            o.terminal_status.is_some() && !self.fill_total_known.contains(&order_seq)
        })
    }

    /// Remove `order_seq` and its adapter metadata.
    fn take_order(&mut self, order_seq: u64) -> Option<TrackedMakerOrder> {
        self.unsynced.remove(&order_seq);
        self.fill_total_known.remove(&order_seq);
        self.reconcile_conflicts.remove(&order_seq);
        self.orders.remove(&order_seq)
    }

    /// Flag `order_seq` for immediate explicit REST reconciliation after an identity conflict.
    pub fn mark_reconcile_conflict(&mut self, order_seq: u64) {
        if self.orders.contains_key(&order_seq) {
            self.reconcile_conflicts.insert(order_seq, 0);
        }
    }

    /// Flag both orders involved in a cross-order `(client_id, order_id)` conflict for explicit
    /// REST reconciliation.
    pub fn mark_identity_conflict(&mut self, by_client_id: u64, by_order_id: u64) {
        self.mark_reconcile_conflict(by_client_id);
        self.mark_reconcile_conflict(by_order_id);
    }

    /// Whether `order_seq` is flagged for explicit REST reconciliation due to an identity conflict.
    pub fn needs_reconciliation(&self, order_seq: u64) -> bool {
        self.reconcile_conflicts.contains_key(&order_seq)
    }

    /// Whether `order_seq` is flagged for conflict reconciliation and due at `now_ms`.
    pub fn is_conflict_reconcile_due(&self, order_seq: u64, now_ms: u64) -> bool {
        self.reconcile_conflicts
            .get(&order_seq)
            .is_some_and(|&due_at| now_ms >= due_at)
    }

    /// Record venue terminal evidence on the tracked order and note whether it carries a fill
    /// total (`TrackedMakerOrder::record_venue_terminal` treats `None` as zero unless `FILLED`).
    fn record_terminal(
        &mut self,
        order_seq: u64,
        status: &str,
        venue_filled_qty: Option<f64>,
        now_ms: u64,
    ) -> bool {
        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return false;
        };
        ord.record_venue_terminal(status, venue_filled_qty, now_ms);
        if venue_filled_qty.is_some_and(f64::is_finite) || status.eq_ignore_ascii_case("filled") {
            self.fill_total_known.insert(order_seq);
        }
        true
    }

    /// Venue evidence that `order_seq` rests (`OPEN` receipt, WS, `/v1/openOrders`,
    /// `/v1/order/{id}`). `UnifiedOms` keeps `PendingCancel` and refuses a terminal order.
    /// Returns `false` if `UnifiedOms` refuses with `OrderIdConflict`.
    fn oms_exchange_open(&mut self, order_seq: u64, order_id: Option<&str>) -> bool {
        let Some(cid) = self.synced_client_id(order_seq) else {
            return true;
        };
        let Some((price, qty)) = self
            .oms
            .get_by_client_id(&cid)
            .map(|o| (o.price, o.original_qty))
        else {
            return true;
        };
        !matches!(
            self.oms
                .on_exchange_open(OmsOrderIdRef::ClientId(&cid), order_id, price, qty),
            Err(OmsError::OrderIdConflict { .. })
        )
    }

    /// Set the tracker state of `order_seq` from `UnifiedOms` after the tracker applied its own
    /// transition for the same event.
    ///
    /// Both must agree for a live `UnifiedOms` order (checked in debug builds and by the
    /// differential test). In release builds `PendingCancel` wins if either side has it, since
    /// cancel retries and reconcile scheduling depend on it. With no live `UnifiedOms` record
    /// (refused at submit, or terminal while the tracker still holds the slot) the tracker's
    /// transition stands.
    fn sync_state(&mut self, order_seq: u64) {
        let derived = self.oms_order(order_seq).and_then(maker_state_of);
        let (Some(derived), Some(ord)) = (derived, self.orders.get_mut(&order_seq)) else {
            return;
        };
        debug_assert_eq!(
            derived, ord.state,
            "UnifiedOms and tracker disagree on the state of order {order_seq}"
        );
        if ord.state != MakerOrderState::PendingCancel {
            ord.state = derived;
        }
    }

    /// Release `order_seq` after the tracker rule allowed it, if `UnifiedOms` agrees.
    ///
    /// The tracker's terminal evidence is pushed into `UnifiedOms` here, as a reconciled
    /// absence carrying the venue-reported fill total (see the type docs). `UnifiedOms` then
    /// releases only once applied fills cover that total. Otherwise the tracker keeps the order
    /// and a later fill or terminal update retries. An order `UnifiedOms` refused at submit is
    /// never released here.
    fn release_if_oms_covered(&mut self, order_seq: u64) -> Option<TrackedMakerOrder> {
        let cid = self.synced_client_id(order_seq)?;
        let ord = self.orders.get(&order_seq)?;
        let terminal = ord.terminal_status.is_some();
        let venue_filled = maker_oms_decimal_from_f64(ord.venue_filled_qty);
        // An order missing from `UnifiedOms` was retired and then evicted: released.
        let mut released = self
            .oms
            .get_by_client_id(&cid)
            .is_none_or(oms_order_released);
        if !released && terminal && !self.fill_total_known.contains(&order_seq) {
            // Terminal with no venue fill total: unknown is not zero. Hold for reconciliation.
            return None;
        }
        if !released
            && terminal
            && let Some(venue_filled) = venue_filled
        {
            let _ = self
                .oms
                .on_reconciled_absent(OmsOrderIdRef::ClientId(&cid), venue_filled);
            released = self
                .oms
                .get_by_client_id(&cid)
                .is_none_or(oms_order_released);
        }
        if !released {
            return None;
        }
        self.take_order(order_seq)
    }

    /// Drop `order_seq` on the caller's authority (`remove`, `drain_all`).
    ///
    /// `UnifiedOms` gets a reconciled absence at its applied fill total, which releases a live
    /// order. A terminal order still waiting for fill coverage keeps that reservation in
    /// `UnifiedOms`: the caller's assertion is not fill evidence.
    fn forget(&mut self, order_seq: u64) -> Option<TrackedMakerOrder> {
        let unsynced = self.unsynced.contains(&order_seq);
        let ord = self.take_order(order_seq)?;
        if !unsynced
            && let Some(filled) = self
                .oms
                .get_by_client_id(&ord.client_id)
                .map(|o| o.filled_qty)
        {
            let _ = self
                .oms
                .on_reconciled_absent(OmsOrderIdRef::ClientId(&ord.client_id), filled);
        }
        Some(ord)
    }

    pub fn on_place_receipt(
        &mut self,
        order_seq: u64,
        http_status: u16,
        order_id: Option<String>,
        status: &str,
    ) {
        let Some(cid) = self.orders.get(&order_seq).map(|o| o.client_id.clone()) else {
            return;
        };
        let requested_oid = order_id.as_deref().filter(|oid| !oid.is_empty());
        let oid_conflict = self.has_order_id_conflict(order_seq, &cid, requested_oid);
        let bindable_oid = (!oid_conflict)
            .then_some(requested_oid)
            .flatten()
            .map(str::to_owned);

        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return;
        };
        if let Some(ref oid) = bindable_oid {
            ord.order_id = Some(oid.clone());
        }
        let is_open_200 = http_status == 200
            && matches!(
                status.to_ascii_uppercase().as_str(),
                "OPEN" | "PARTIALLY_FILLED" | "NEW"
            );
        if is_open_200 {
            ord.was_ever_open = true;
            if ord.state != MakerOrderState::PendingCancel {
                ord.state = MakerOrderState::Open;
            }
        } else if ord.state == MakerOrderState::PendingCreate {
            ord.state = MakerOrderState::GatewayAccepted202;
        }
        if oid_conflict {
            self.mark_reconcile_conflict(order_seq);
        }
        if !self.unsynced.contains(&order_seq) {
            let _ = self
                .oms
                .on_gateway_accepted_202(&cid, bindable_oid.as_deref());
            if is_open_200 {
                let _ = self.oms_exchange_open(order_seq, None);
            }
        }
        self.sync_state(order_seq);
    }

    /// Definitive placement refusal (the venue never created the order).
    ///
    /// Releases through `UnifiedOms`, which keeps the reservation when the order already has
    /// venue evidence (`OPEN` or a fill): such an order stays tracked and `None` is returned.
    /// The live loop calls this only for a just-submitted order, which has no such evidence.
    pub fn on_place_rejected(&mut self, order_seq: u64) -> Option<TrackedMakerOrder> {
        if !self.orders.contains_key(&order_seq) {
            return None;
        }
        if self.unsynced.contains(&order_seq) {
            return self.take_order(order_seq);
        }
        let cid = self.synced_client_id(order_seq)?;
        let _ = self.oms.on_exchange_rejected(
            OmsOrderIdRef::ClientId(&cid),
            OmsRejectedRequest::Place,
            RejectEffect::OriginalSurvives,
            "PLACE_REJECTED",
            None,
        );
        if self
            .oms
            .get_by_client_id(&cid)
            .is_none_or(oms_order_released)
        {
            return self.take_order(order_seq);
        }
        None
    }

    pub fn request_cancel(&mut self, order_seq: u64, now_ms: u64) -> Option<&TrackedMakerOrder> {
        let ord = self.orders.get_mut(&order_seq)?;
        ord.state = MakerOrderState::PendingCancel;
        if ord.cancel_requested_at_ms.is_none() {
            ord.cancel_requested_at_ms = Some(now_ms);
        }
        if let Some(cid) = self.synced_client_id(order_seq) {
            // Refused only for a terminal `UnifiedOms` order, which keeps its own state.
            let _ = self.oms.request_cancel(OmsOrderIdRef::ClientId(&cid));
        }
        self.sync_state(order_seq);
        self.orders.get(&order_seq)
    }

    /// Process the synchronous response to `cancel_by_client_id` / `cancel_by_order_id`.
    ///
    /// Never releases the order: the order stays `PendingCancel` with its worst-case reservation
    /// until a WS terminal update or `/v1/order/{id}` proves it terminal with every fill applied.
    /// A `200` body reporting `FILLED` is recorded as fill evidence, which can only extend the
    /// reservation. `ORDER_NOT_FOUND` is recorded in `UnifiedOms`, which keeps `PendingCancel`.
    pub fn on_cancel_response(&mut self, order_seq: u64, outcome: &CancelRpcOutcome, now_ms: u64) {
        if let CancelRpcOutcome::GatewayTerminal { status } = outcome
            && status.eq_ignore_ascii_case("filled")
        {
            self.record_terminal(order_seq, status, None, now_ms);
        }
        if matches!(outcome, CancelRpcOutcome::OrderNotFound)
            && self
                .orders
                .get(&order_seq)
                .is_some_and(|ord| ord.state == MakerOrderState::PendingCancel)
            && let Some(cid) = self.synced_client_id(order_seq)
        {
            let _ = self
                .oms
                .on_cancel_order_not_found(OmsOrderIdRef::ClientId(&cid));
        }
        self.sync_state(order_seq);
    }

    /// Apply an observed fill (by `client_id` or `order_id`) that carries no trade id.
    ///
    /// Each call counts as a distinct fill; the caller dedups. Prefer
    /// [`Self::on_trade_fill_observed`]. Returns the released order as that method does.
    pub fn on_fill_observed(
        &mut self,
        client_id: Option<&str>,
        order_id: Option<&str>,
        fill_qty: f64,
    ) -> Option<TrackedMakerOrder> {
        self.apply_fill(None, client_id, order_id, fill_qty)
    }

    /// Apply an observed fill (by `client_id` or `order_id`), deduplicated by `trade_key` in
    /// `UnifiedOms`. `trade_key` must identify the fill within the market (the live loop uses
    /// `marketId:orderId:tradeId`). A repeated key changes nothing and returns `None`.
    ///
    /// Returns the released order once it is fully filled, or once the venue has reported it
    /// terminal and this fill accounts for the last venue-reported filled quantity. A fill that
    /// matches no tracked order changes nothing.
    pub fn on_trade_fill_observed(
        &mut self,
        trade_key: &str,
        client_id: Option<&str>,
        order_id: Option<&str>,
        fill_qty: f64,
    ) -> Option<TrackedMakerOrder> {
        self.apply_fill(Some(trade_key), client_id, order_id, fill_qty)
    }

    fn apply_fill(
        &mut self,
        trade_key: Option<&str>,
        client_id: Option<&str>,
        order_id: Option<&str>,
        fill_qty: f64,
    ) -> Option<TrackedMakerOrder> {
        let seq = match self.lookup_order_identity(client_id, order_id) {
            OrderIdentityLookup::Matched(seq) => seq,
            OrderIdentityLookup::NotFound => {
                // An unmatched fill never shrinks another order's slot. Its trade key is still
                // recorded (as an orphan fill naming no order), like the live loop's own dedup, so
                // a replay after the order id becomes known is not applied twice.
                if let Some(key) = trade_key
                    && let Some(qty) =
                        maker_oms_decimal_from_f64(fill_qty).filter(|q| *q > Decimal::ZERO)
                {
                    let _ = self.oms.on_fill(OmsFill {
                        trade_id: key.to_owned(),
                        order_id: None,
                        client_id: None,
                        venue_id: MAKER_OMS_VENUE,
                        market_id: MAKER_OMS_MARKET,
                        side: OmsSide::Buy,
                        fill_qty: qty,
                        fill_price: Decimal::ONE,
                        fee: Decimal::ZERO,
                        timestamp_ns: 0,
                    });
                }
                return None;
            }
            OrderIdentityLookup::Conflict {
                by_client_id,
                by_order_id,
            } => {
                self.mark_identity_conflict(by_client_id, by_order_id);
                return None;
            }
            OrderIdentityLookup::RetiredConflict { by_client_id } => {
                self.mark_reconcile_conflict(by_client_id);
                return None;
            }
        };
        if let Some(cid) = self.synced_client_id(seq)
            && let Some(qty) = maker_oms_decimal_from_f64(fill_qty).filter(|q| *q > Decimal::ZERO)
            && let Some((side, price)) = self.oms.get_by_client_id(&cid).map(|o| (o.side, o.price))
        {
            let trade_id = trade_key.map_or_else(
                || {
                    self.local_fill_keys = self.local_fill_keys.wrapping_add(1);
                    format!("local-fill-{}", self.local_fill_keys)
                },
                str::to_owned,
            );
            // Forward both `client_id` and `order_id` faithfully so `UnifiedOms::OrderIdConflict`
            // remains enforceable even if `order_id` is bound to a retired order.
            let oms_order_id = order_id.filter(|s| !s.is_empty()).map(str::to_owned);
            match self.oms.on_fill(OmsFill {
                trade_id,
                order_id: oms_order_id,
                client_id: Some(cid),
                venue_id: MAKER_OMS_VENUE,
                market_id: MAKER_OMS_MARKET,
                side,
                fill_qty: qty,
                fill_price: price,
                fee: Decimal::ZERO,
                timestamp_ns: 0,
            }) {
                Ok(outcome) if outcome.duplicate_fill => return None,
                Ok(_) => {}
                Err(_) => {
                    self.mark_reconcile_conflict(seq);
                    return None;
                }
            }
        }
        // A fill `UnifiedOms` could not apply (non-positive or non-finite size, or an order it
        // refused at submit) still updates the tracker, like the engine, but `UnifiedOms` then
        // keeps the order reserved and the release check below holds it.
        let ord = self.orders.get_mut(&seq)?;
        ord.was_ever_open = true;
        ord.remaining_qty = (ord.remaining_qty - fill_qty).max(0.0);
        let fully_filled = ord.remaining_qty <= 1e-12;
        let terminal_and_accounted =
            ord.terminal_status.is_some() && !ord.has_unapplied_venue_fill();
        if (fully_filled || terminal_and_accounted)
            && let Some(released) = self.release_if_oms_covered(seq)
        {
            return Some(released);
        }
        self.sync_state(seq);
        None
    }

    /// Apply venue terminal evidence (`orders` WS channel, `recentClosedOrders`, or
    /// `/v1/order/{id}` after a complete fills backfill).
    ///
    /// `venue_filled_qty` is the cumulative filled quantity the venue reports
    /// (`originalSize − remainingSize`); `None` means unknown, which counts as fully filled for
    /// `FILLED` and as nothing for other statuses. Returns the released order when every
    /// reported fill is already applied and `UnifiedOms` agrees. Otherwise the order keeps its
    /// reservation and is scheduled for REST reconciliation; the fill path releases it once the
    /// fill arrives.
    ///
    /// `now_ms == 0` asks for immediate reconciliation.
    pub fn on_venue_terminal(
        &mut self,
        order_seq: u64,
        status: &str,
        venue_filled_qty: Option<f64>,
        now_ms: u64,
    ) -> Option<TrackedMakerOrder> {
        if !self.record_terminal(order_seq, status, venue_filled_qty, now_ms) {
            return None;
        }
        if self
            .orders
            .get(&order_seq)
            .is_some_and(TrackedMakerOrder::has_unapplied_venue_fill)
        {
            return None;
        }
        self.release_if_oms_covered(order_seq)
    }

    /// Reconcile an unresolved order against `/v1/order/{id}` and `/v1/openOrders`.
    ///
    /// Absence from `/v1/openOrders` counts as terminal evidence only when `/v1/order/{id}` was
    /// actually asked and had no record (`DirectLookup::NotFound`); a skipped lookup proves
    /// nothing. Any `Terminal` result still needs a complete fills backfill before release.
    pub fn evaluate_reconciliation(
        &mut self,
        order_seq: u64,
        direct: DirectLookup<'_>,
        in_open_orders: bool,
    ) -> ReconcileOrderAction {
        let action = self.classify_reconciliation(order_seq, direct, in_open_orders);
        self.sync_state(order_seq);
        action
    }

    fn classify_reconciliation(
        &mut self,
        order_seq: u64,
        direct: DirectLookup<'_>,
        in_open_orders: bool,
    ) -> ReconcileOrderAction {
        let Some(cid) = self.orders.get(&order_seq).map(|o| o.client_id.clone()) else {
            return ReconcileOrderAction::NoChange;
        };
        if let DirectLookup::Found(v) = direct {
            let cid_consistent = v.client_id.as_deref().is_none_or(|vcid| vcid == cid);
            let v_oid = (!v.order_id.is_empty()).then_some(v.order_id.as_str());
            let oid_conflict = self.has_order_id_conflict(order_seq, &cid, v_oid);
            if !cid_consistent || oid_conflict {
                self.mark_reconcile_conflict(order_seq);
                return ReconcileOrderAction::Unresolved {
                    reason: if !cid_consistent {
                        format!(
                            "reconcile client_id mismatch: expected {cid}, got {:?}",
                            v.client_id
                        )
                    } else {
                        format!(
                            "reconcile order_id {:?} conflicts with another order",
                            v.order_id
                        )
                    },
                };
            }
            if let Some(ord) = self.orders.get_mut(&order_seq)
                && ord.order_id.is_none()
            {
                ord.order_id = Some(v.order_id.clone());
            }
            if v.is_open() {
                let oms_open_ok = self.oms_exchange_open(order_seq, v_oid);
                if !oms_open_ok {
                    self.mark_reconcile_conflict(order_seq);
                    return ReconcileOrderAction::Unresolved {
                        reason: format!(
                            "UnifiedOms rejected open reconciliation for conflicting order_id {:?}",
                            v.order_id
                        ),
                    };
                }
                let Some(ord) = self.orders.get_mut(&order_seq) else {
                    return ReconcileOrderAction::NoChange;
                };
                // The venue has a documented record of the order: the evidence gap is closed.
                ord.unresolved_evidence_rounds = 0;
                ord.was_ever_open = true;
                if matches!(
                    ord.state,
                    MakerOrderState::PendingCreate | MakerOrderState::GatewayAccepted202
                ) {
                    ord.state = MakerOrderState::Open;
                }
                let pending_cancel = ord.state == MakerOrderState::PendingCancel;
                self.reconcile_conflicts.remove(&order_seq);
                if pending_cancel {
                    return ReconcileOrderAction::NeedsCancelRetry;
                }
                return ReconcileOrderAction::NoChange;
            }
            if v.is_terminal() {
                self.reconcile_conflicts.remove(&order_seq);
                return ReconcileOrderAction::Terminal {
                    status: v.status.to_ascii_lowercase(),
                    venue_filled_qty: v.filled_qty,
                };
            }
            if is_known_intermediate_order_status(&v.status) {
                // The venue has the order in a documented intermediate state (`ACK`,
                // `CANCEL_PENDING`, ...): it exists, so it is neither open for a cancel retry
                // nor proven gone.
                if let Some(ord) = self.orders.get_mut(&order_seq) {
                    ord.unresolved_evidence_rounds = 0;
                }
                self.reconcile_conflicts.remove(&order_seq);
                return ReconcileOrderAction::NoChange;
            }
            return ReconcileOrderAction::Unresolved {
                reason: format!("undocumented order status {:?}", v.status),
            };
        }
        if in_open_orders {
            let ord_oid = self.orders.get(&order_seq).and_then(|o| o.order_id.clone());
            let oid_conflict = self.has_order_id_conflict(order_seq, &cid, ord_oid.as_deref());
            let oms_open_ok =
                !oid_conflict && self.oms_exchange_open(order_seq, ord_oid.as_deref());
            if !oms_open_ok {
                self.mark_reconcile_conflict(order_seq);
                return ReconcileOrderAction::Unresolved {
                    reason: format!(
                        "conflicting order_id {:?} during open-orders reconciliation",
                        ord_oid
                    ),
                };
            }
            let Some(ord) = self.orders.get_mut(&order_seq) else {
                return ReconcileOrderAction::NoChange;
            };
            ord.unresolved_evidence_rounds = 0;
            ord.was_ever_open = true;
            if matches!(
                ord.state,
                MakerOrderState::PendingCreate | MakerOrderState::GatewayAccepted202
            ) {
                ord.state = MakerOrderState::Open;
            }
            let pending_cancel = ord.state == MakerOrderState::PendingCancel;
            self.reconcile_conflicts.remove(&order_seq);
            if pending_cancel {
                return ReconcileOrderAction::NeedsCancelRetry;
            }
            return ReconcileOrderAction::NoChange;
        }
        let Some(ord) = self.orders.get(&order_seq) else {
            return ReconcileOrderAction::NoChange;
        };
        if let Some(status) = ord.terminal_status.clone() {
            // The venue already reported this order terminal (WS or a `200` cancel body), so a
            // `/v1/order/{id}` 404 adds nothing. Keep the earlier status and the fill quantity it
            // reported, and let the caller wait for those fills.
            return ReconcileOrderAction::Terminal {
                status,
                venue_filled_qty: None,
            };
        }
        // Absent from `/v1/openOrders`, and either `/v1/order/{id}` had no record or there is no
        // `order_id` to ask (an uncertain placement). Neither proves the order terminal: a 404
        // only says the venue has no record for this account, and it may still be queued in the
        // gateway. Only the order's own history row, or a WS terminal update, can release it.
        ReconcileOrderAction::NeedsHistoryLookup
    }

    /// Classify an order from its `/v1/orders` row after `NeedsHistoryLookup`.
    ///
    /// A terminal row is release evidence with the row's cumulative fill quantity (release
    /// still needs a complete fills backfill). No row is `Unresolved`. A non-terminal row is
    /// handled like `/v1/order/{id}`.
    pub fn evaluate_history(
        &mut self,
        order_seq: u64,
        history: HistoryLookup<'_>,
    ) -> ReconcileOrderAction {
        match history {
            HistoryLookup::NotFound => {
                if self.orders.contains_key(&order_seq) {
                    ReconcileOrderAction::Unresolved {
                        reason: "absent from /v1/openOrders, /v1/order and /v1/orders".to_owned(),
                    }
                } else {
                    ReconcileOrderAction::NoChange
                }
            }
            HistoryLookup::Found(v) => {
                let in_open = v.is_open();
                self.evaluate_reconciliation(order_seq, DirectLookup::Found(v), in_open)
            }
        }
    }

    /// Record terminal evidence from a reconcile lookup without releasing, so the fills window
    /// of the same round can cover every fill the venue reported. Idempotent: reported fill
    /// quantities only ratchet upward. The evidence stays in the tracker; `UnifiedOms` keeps
    /// the order's full live reservation until release (see the type docs).
    pub fn record_terminal_evidence(
        &mut self,
        order_seq: u64,
        status: &str,
        venue_filled_qty: Option<f64>,
        now_ms: u64,
    ) {
        self.record_terminal(order_seq, status, venue_filled_qty, now_ms);
    }

    /// Count a reconcile round without authoritative evidence and schedule the next one with the
    /// usual backoff. Returns the number of such rounds so the caller can fail closed at
    /// `MAX_UNRESOLVED_EVIDENCE_ROUNDS`.
    pub fn record_unresolved_round(&mut self, order_seq: u64, now_ms: u64) -> u32 {
        self.record_reconcile_no_change(order_seq, now_ms);
        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return 0;
        };
        ord.unresolved_evidence_rounds = ord.unresolved_evidence_rounds.saturating_add(1);
        ord.unresolved_evidence_rounds
    }

    /// Drop a tracked order on the caller's authority. `UnifiedOms` releases a live order at
    /// its applied fill total; see [`Self::drain_all`].
    pub fn remove(&mut self, order_seq: u64) -> Option<TrackedMakerOrder> {
        self.forget(order_seq)
    }

    /// Resolve `(client_id, order_id)` independently across all tracked orders and `UnifiedOms`.
    ///
    /// Never collapses a cross-order `(client_id -> B, order_id -> A)` conflict into a single
    /// match: callers receive [`OrderIdentityLookup::Conflict`] or
    /// [`OrderIdentityLookup::RetiredConflict`] and must refuse mutation/release and flag the
    /// affected order(s) for explicit reconciliation.
    pub fn lookup_order_identity(
        &self,
        client_id: Option<&str>,
        order_id: Option<&str>,
    ) -> OrderIdentityLookup {
        let cid_opt = client_id.filter(|s| !s.is_empty());
        let oid_opt = order_id.filter(|s| !s.is_empty());

        let by_cid = cid_opt.and_then(|cid| {
            self.orders
                .iter()
                .find_map(|(&seq, ord)| (ord.client_id == cid).then_some(seq))
        });

        let oid_matches: Vec<u64> = oid_opt
            .map(|oid| {
                self.orders
                    .iter()
                    .filter_map(|(&seq, ord)| (ord.order_id.as_deref() == Some(oid)).then_some(seq))
                    .collect()
            })
            .unwrap_or_default();

        match by_cid {
            Some(cid_seq) => {
                if let Some(&other_oid_seq) = oid_matches.iter().find(|&&s| s != cid_seq) {
                    return OrderIdentityLookup::Conflict {
                        by_client_id: cid_seq,
                        by_order_id: other_oid_seq,
                    };
                }
                if let Some(oid) = oid_opt
                    && let Some(ord) = self.orders.get(&cid_seq)
                    && self
                        .oms
                        .get_by_order_id(MAKER_OMS_VENUE, oid)
                        .is_some_and(|o| o.client_id != ord.client_id)
                {
                    return OrderIdentityLookup::RetiredConflict {
                        by_client_id: cid_seq,
                    };
                }
                OrderIdentityLookup::Matched(cid_seq)
            }
            None => {
                if oid_matches.is_empty() {
                    return OrderIdentityLookup::NotFound;
                }
                if oid_matches.len() > 1 {
                    return OrderIdentityLookup::Conflict {
                        by_client_id: oid_matches[0],
                        by_order_id: oid_matches[1],
                    };
                }
                let oid_seq = oid_matches[0];
                if let Some(cid) = cid_opt
                    && self
                        .orders
                        .get(&oid_seq)
                        .is_some_and(|ord| ord.client_id != cid)
                {
                    return OrderIdentityLookup::RetiredConflict {
                        by_client_id: oid_seq,
                    };
                }
                if let Some(oid) = oid_opt
                    && let Some(ord) = self.orders.get(&oid_seq)
                    && self
                        .oms
                        .get_by_order_id(MAKER_OMS_VENUE, oid)
                        .is_some_and(|o| o.client_id != ord.client_id)
                {
                    return OrderIdentityLookup::RetiredConflict {
                        by_client_id: oid_seq,
                    };
                }
                OrderIdentityLookup::Matched(oid_seq)
            }
        }
    }

    pub fn find_seq(&self, client_id: Option<&str>, order_id: Option<&str>) -> Option<u64> {
        match self.lookup_order_identity(client_id, order_id) {
            OrderIdentityLookup::Matched(seq) => Some(seq),
            OrderIdentityLookup::NotFound
            | OrderIdentityLookup::Conflict { .. }
            | OrderIdentityLookup::RetiredConflict { .. } => None,
        }
    }

    /// Backfill missing `order_id` when `/v1/openOrders` confirms a `PendingCreate`/`GatewayAccepted202`
    /// order so follow-up `/v1/order/{id}` direct lookups can verify it.
    pub fn set_order_id(&mut self, order_seq: u64, order_id: &str) {
        if let Some(ord) = self.orders.get_mut(&order_seq)
            && ord.order_id.is_none()
        {
            ord.order_id = Some(order_id.to_owned());
        }
    }

    /// Promote a tracked order to confirmed `Open` when observed resting via private WS.
    /// Returns `(order_seq, needs_cancel_retry)` if matched unambiguously. On identity conflict,
    /// refuses to mutate either order, flags affected order(s) for explicit reconciliation, and
    /// returns `None`.
    pub fn mark_open(
        &mut self,
        client_id: Option<&str>,
        order_id: Option<&str>,
    ) -> Option<(u64, bool)> {
        let seq = match self.lookup_order_identity(client_id, order_id) {
            OrderIdentityLookup::Matched(seq) => seq,
            OrderIdentityLookup::NotFound => return None,
            OrderIdentityLookup::Conflict {
                by_client_id,
                by_order_id,
            } => {
                self.mark_identity_conflict(by_client_id, by_order_id);
                return None;
            }
            OrderIdentityLookup::RetiredConflict { by_client_id } => {
                self.mark_reconcile_conflict(by_client_id);
                return None;
            }
        };
        let oid_opt = order_id.filter(|s| !s.is_empty());
        if !self.oms_exchange_open(seq, oid_opt) {
            self.mark_reconcile_conflict(seq);
            return None;
        }
        let ord = self.orders.get_mut(&seq)?;
        if let Some(oid) = oid_opt
            && ord.order_id.is_none()
        {
            ord.order_id = Some(oid.to_owned());
        }
        ord.was_ever_open = true;
        if matches!(
            ord.state,
            MakerOrderState::PendingCreate | MakerOrderState::GatewayAccepted202
        ) {
            ord.state = MakerOrderState::Open;
        }
        self.sync_state(seq);
        let pending_cancel = self
            .orders
            .get(&seq)
            .is_some_and(|o| o.state == MakerOrderState::PendingCancel);
        Some((seq, pending_cancel))
    }

    /// Return order sequences currently due for REST reconciliation at `now_ms`.
    pub fn due_reconcile_seqs(&self, now_ms: u64, private_ws_healthy: bool) -> Vec<u64> {
        self.orders
            .values()
            .filter(|ord| {
                if self.is_conflict_reconcile_due(ord.order_seq, now_ms) {
                    return true;
                }
                if now_ms < ord.next_reconcile_at_ms {
                    return false;
                }
                let pending_cancel_due = ord.state == MakerOrderState::PendingCancel
                    && (!private_ws_healthy
                        || ord
                            .cancel_requested_at_ms
                            .is_some_and(|t| now_ms.saturating_sub(t) >= 1_000));
                let venue_filled_due = ord
                    .venue_filled_at_ms
                    .is_some_and(|t| t == 0 || now_ms.saturating_sub(t) >= 250);
                // Held for its unknown fill total (see the type docs); reconcile to learn it.
                let fill_total_due = ord.terminal_status.is_some()
                    && !self.fill_total_known.contains(&ord.order_seq);
                pending_cancel_due || venue_filled_due || fill_total_due
            })
            .map(|ord| ord.order_seq)
            .collect()
    }

    /// Record an inconclusive REST reconciliation (`NoChange`), scheduling exponential backoff:
    /// `2s -> 4s -> 8s -> 16s -> 32s -> 60s`.
    pub fn record_reconcile_no_change(&mut self, order_seq: u64, now_ms: u64) {
        if let Some(ord) = self.orders.get_mut(&order_seq) {
            ord.reconcile_attempts = ord.reconcile_attempts.saturating_add(1);
            let shift = ord.reconcile_attempts.saturating_sub(1).min(5);
            let backoff_ms = (2_000_u64 << shift).min(60_000);
            ord.next_reconcile_at_ms = now_ms.saturating_add(backoff_ms);
            if let Some(due_at) = self.reconcile_conflicts.get_mut(&order_seq) {
                *due_at = ord.next_reconcile_at_ms;
            }
        }
    }

    /// Record a reconcile round where a complete fills backfill still left venue-reported fills
    /// unapplied (fills index lag). The order keeps its slot and worst-case reservation and is
    /// retried in 1 s. Returns the number of such rounds so the caller can fail closed.
    pub fn record_unapplied_terminal_fill(&mut self, order_seq: u64, now_ms: u64) -> u32 {
        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return 0;
        };
        ord.venue_filled_at_ms.get_or_insert(now_ms);
        ord.unapplied_fill_attempts = ord.unapplied_fill_attempts.saturating_add(1);
        ord.next_reconcile_at_ms = now_ms.saturating_add(1_000);
        if let Some(due_at) = self.reconcile_conflicts.get_mut(&order_seq) {
            *due_at = ord.next_reconcile_at_ms;
        }
        ord.unapplied_fill_attempts
    }

    /// Defer a reconcile round because the IP budget cannot fund it yet. Retries in 1 s and is
    /// not counted as fills lag or as an inconclusive round. Returns how long this order's
    /// reconciliation has been deferred, so the caller can fail closed when the budget does not
    /// recover.
    pub fn defer_for_budget(&mut self, order_seq: u64, now_ms: u64) -> u64 {
        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return 0;
        };
        ord.next_reconcile_at_ms = now_ms.saturating_add(1_000);
        if let Some(due_at) = self.reconcile_conflicts.get_mut(&order_seq) {
            *due_at = ord.next_reconcile_at_ms;
        }
        let since = *ord.budget_deferred_since_ms.get_or_insert(now_ms);
        now_ms.saturating_sub(since)
    }

    /// Clear the budget-deferral clock after a funded reconcile round for `order_seq`.
    pub fn clear_budget_deferral(&mut self, order_seq: u64) {
        if let Some(ord) = self.orders.get_mut(&order_seq) {
            ord.budget_deferred_since_ms = None;
        }
    }

    /// Drop every tracked order on the caller's authority (venue-verified cancel-all recovery,
    /// verified clean shutdown). `UnifiedOms` releases each live order at its applied fill
    /// total; a terminal order still waiting for fill coverage keeps that reservation there.
    pub fn drain_all(&mut self) -> Vec<TrackedMakerOrder> {
        let keys: Vec<u64> = self.orders.keys().copied().collect();
        keys.into_iter().filter_map(|k| self.forget(k)).collect()
    }
}

// ─── Turnover records for the shared `ExecutionJournal` ──────────────────────
//
// `--canary` restart safety uses `crate::execution::ExecutionJournal`. Intent mapping:
// open -> `IntentPendingCreate`, gateway 200/202 -> `IntentAccepted202` (unresolved),
// guaranteed-unsent -> `IntentCancelledLocally`, venue/hedge terminal -> `IntentTerminal`.
// Quantities and prices are f64 `Display` strings (shortest round-trip representation).
// Journal times are wall-clock milliseconds converted to `JournalNs` here, at the boundary.

/// `track` recorded in the turnover `SessionStart`.
pub const TURNOVER_JOURNAL_TRACK: &str = "arcus_rh_turnover";
/// `venue` recorded in the turnover `SessionStart` (the session spans both legs).
pub const TURNOVER_JOURNAL_SESSION_VENUE: &str = "arcus+lighter_rh";
/// `venue` of Arcus maker intents.
pub const ARCUS_JOURNAL_VENUE: &str = "arcus";
/// `venue` of Lighter-RH hedge intents.
pub const LIGHTER_RH_JOURNAL_VENUE: &str = "lighter_rh";

/// Convert a wall-clock journal write time in milliseconds to [`JournalNs`].
pub fn journal_ns_from_ms(journal_ms: u64) -> Result<JournalNs> {
    journal_ms
        .checked_mul(1_000_000)
        .map(JournalNs)
        .with_context(|| format!("journal_ms {journal_ms} overflows nanoseconds"))
}

/// Exact-decimal audit string for an f64 quantity, price, or position.
pub fn turnover_journal_decimal(value: f64) -> String {
    format!("{value}")
}

const fn journal_side(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    }
}

/// `SessionStart` with the turnover session parameters.
pub fn turnover_session_start_record(
    cfg: &ArcusRhTurnoverConfig,
    session_epoch: u16,
    journal_ms: u64,
) -> Result<ExecutionJournalRecord> {
    Ok(ExecutionJournalRecord::SessionStart {
        session_epoch,
        venue: TURNOVER_JOURNAL_SESSION_VENUE.to_owned(),
        track: TURNOVER_JOURNAL_TRACK.to_owned(),
        symbol: cfg.symbol.clone(),
        journal_ns: journal_ns_from_ms(journal_ms)?,
        context: Some(TurnoverSessionContext {
            network: cfg.network.clone(),
            arcus_symbol: cfg.arcus_symbol.clone(),
            lighter_rh_market_id: cfg.lighter_rh_market_id,
            dry_run: cfg.dry_run,
            live_enabled: cfg.live_enabled,
        }),
    })
}

/// Intent opened before dispatch (`IntentPendingCreate`): unresolved until a terminal or
/// not-sent record.
pub fn turnover_intent_open_record(
    inp: TurnoverIntentOpenInput<'_>,
) -> Result<ExecutionJournalRecord> {
    Ok(ExecutionJournalRecord::IntentPendingCreate {
        client_id: inp.intent_id.to_owned(),
        venue: inp.venue.to_owned(),
        market_id: inp.market_id,
        side: journal_side(inp.side).to_owned(),
        qty: turnover_journal_decimal(inp.qty),
        price: turnover_journal_decimal(inp.price),
        journal_ns: journal_ns_from_ms(inp.journal_ms)?,
        kind: Some(inp.kind.to_owned()),
    })
}

/// Gateway 200/202 submit acknowledgment (`IntentAccepted202`): still UNRESOLVED.
pub fn turnover_intent_accepted_record(
    client_id: &str,
    order_id: Option<String>,
    http_status: u16,
    status: String,
    journal_ms: u64,
) -> Result<ExecutionJournalRecord> {
    Ok(ExecutionJournalRecord::IntentAccepted202 {
        client_id: client_id.to_owned(),
        order_id,
        journal_ns: journal_ns_from_ms(journal_ms)?,
        http_status: Some(http_status),
        status: Some(status),
    })
}

/// Guaranteed-unsent intent (`IntentCancelledLocally`): resolves it. Use only when the
/// venue provably never accepted the request.
pub fn turnover_intent_not_sent_record(
    intent_id: &str,
    reason: String,
    journal_ms: u64,
) -> Result<ExecutionJournalRecord> {
    Ok(ExecutionJournalRecord::IntentCancelledLocally {
        client_id: intent_id.to_owned(),
        reason,
        journal_ns: journal_ns_from_ms(journal_ms)?,
    })
}

/// Terminal intent (`IntentTerminal`) with the fill and both venue positions for audit.
pub fn turnover_intent_terminal_record(
    inp: TurnoverIntentTerminalInput<'_>,
) -> Result<ExecutionJournalRecord> {
    Ok(ExecutionJournalRecord::IntentTerminal {
        client_id: inp.intent_id.to_owned(),
        order_id: inp.order_id,
        status: inp.status.to_owned(),
        filled_qty: turnover_journal_decimal(inp.filled_qty),
        avg_price: Some(turnover_journal_decimal(inp.avg_px)),
        journal_ns: journal_ns_from_ms(inp.journal_ms)?,
        positions: Some(TurnoverPositionAudit {
            arc_pos: Some(turnover_journal_decimal(inp.arc_pos)),
            rh_pos: Some(turnover_journal_decimal(inp.rh_pos)),
            open_orders_arcus: None,
            open_orders_rh: None,
        }),
    })
}

/// Best-effort post-failure venue evidence for `ShutdownUnverified`. `None` = not observed.
pub fn turnover_shutdown_audit(
    open_orders_arcus: Option<usize>,
    open_orders_rh: Option<usize>,
    arc_pos: Option<f64>,
    rh_pos: Option<f64>,
) -> TurnoverPositionAudit {
    TurnoverPositionAudit {
        arc_pos: arc_pos.map(turnover_journal_decimal),
        rh_pos: rh_pos.map(turnover_journal_decimal),
        open_orders_arcus,
        open_orders_rh,
    }
}

/// Exclusive state-file lock handle. Keep alive for the duration of a live session.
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
        .context("state file is already locked by another session")?;
    File::open(parent)?.sync_all()?;
    Ok(file)
}

#[cfg(test)]
mod legacy_maker_oms;
#[cfg(test)]
mod maker_oms_differential_tests;
#[cfg(test)]
mod slot_reservation_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ExecutionJournal;

    fn test_cfg() -> ArcusRhTurnoverConfig {
        ArcusRhTurnoverConfig {
            symbol: "NVDA".to_owned(),
            arcus_symbol: "NVDA-USD".to_owned(),
            lighter_rh_market_id: 15,
            symbol_id: 1005,
            tick_size: 0.01,
            lot_size: 0.01,
            min_order_size: 0.01,
            min_notional_usd: 10.0,
            clip_usd: 100.0,
            max_inventory_usd: 200.0,
            allocated_capital_usd: 500.0,
            daily_loss_limit_pct: 0.05,
            max_daily_loss_usd: 25.0,
            arcus_maker_fee_bps: 0.0,
            arcus_taker_fee_bps: 2.1375,
            rh_taker_fee_bps: 0.0,
            fx_drag_bps: 1.0,
            entry_edge_bps: 0.0,
            hedge_delay_ms: 330,
            submit_rtt_ms: 50,
            cancel_rtt_ms: 50,
            max_book_age_ms: 2_000,
            ..Default::default()
        }
    }

    fn book(bid: f64, ask: f64, sz: f64, ts: u64) -> VenueBook {
        VenueBook {
            bid_px: bid,
            ask_px: ask,
            bid_sz: sz,
            ask_sz: sz,
            source_ms: ts,
            receipt_ms: ts,
        }
    }

    #[test]
    fn config_rejects_zero_hedge_delay_and_unsafe_live_defaults() {
        let mut cfg = test_cfg();
        cfg.hedge_delay_ms = 0;
        assert!(cfg.validate().is_err());

        let safe = test_cfg();
        assert!(safe.validate().is_ok());
        // Fail-closed live gate refuses dry_run=true / live_enabled=false / missing flag.
        assert!(safe.validate_live_canary(true).is_err());

        let mut live = test_cfg();
        live.dry_run = false;
        live.live_enabled = true;
        // Must still refuse live canary while shm_enabled = false!
        assert!(live.validate_live_canary(true).is_err());
        live.shm_enabled = true;
        assert!(live.validate_live_canary(false).is_err());
        assert!(live.validate_live_canary(true).is_ok());
    }

    #[test]
    fn monotonic_clock_guard_rejects_regression_on_every_callback() {
        let mut eng = ArcusRhTurnoverEngine::new(test_cfg()).unwrap();
        eng.on_book(
            10_000,
            book(99.98, 100.02, 5.0, 10_000),
            book(99.99, 100.01, 5.0, 10_000),
        )
        .unwrap();
        assert!(
            eng.on_book(
                9_999,
                book(99.98, 100.02, 5.0, 9_999),
                book(99.99, 100.01, 5.0, 9_999)
            )
            .is_err()
        );
        assert_eq!(eng.halt_reason(), Some(HaltReason::ClockRegression));

        let mut eng2 = ArcusRhTurnoverEngine::new(test_cfg()).unwrap();
        eng2.reconcile_positions(5_000, 0.0, 0.0).unwrap();
        assert!(
            eng2.on_passive_fill(4_999, OrderSide::Buy, None, 1.0, 100.0)
                .is_err()
        );

        let mut eng3 = ArcusRhTurnoverEngine::new(test_cfg()).unwrap();
        eng3.reconcile_positions(5_000, 0.0, 0.0).unwrap();
        assert!(eng3.on_cancel_ack(4_999, OrderSide::Buy, None).is_err());
    }

    #[test]
    fn passive_fill_takes_precedence_over_cancel_in_flight() {
        let mut eng = ArcusRhTurnoverEngine::new(test_cfg()).unwrap();
        let step = eng
            .on_book(
                10_000,
                book(99.98, 100.02, 5.0, 10_000),
                book(99.99, 100.01, 5.0, 10_000),
            )
            .unwrap();
        let (bid_seq, bid_px, bid_qty) = match step.quote_actions[0].unwrap() {
            QuoteActionKind::PlacePostOnly {
                side: OrderSide::Buy,
                price,
                qty,
                order_seq,
            } => (order_seq, price, qty),
            other => panic!("unexpected action {other:?}"),
        };

        // Trigger a cancel on Bid via stale book withdrawal -> Bid slot becomes CancelPending.
        let stale_step = eng
            .on_book(
                15_000,
                book(99.98, 100.02, 5.0, 10_000),
                book(99.99, 100.01, 5.0, 15_000),
            )
            .unwrap();
        assert!(stale_step.withdrew_stale);
        let (worst_long_before_ack, _) = eng.arc_worst_case_bounds();
        assert!((worst_long_before_ack - bid_qty).abs() < 1e-9);

        // Passive fill arrives BEFORE cancel ack! Must be accounted and schedule 330 ms hedge.
        eng.on_passive_fill(15_010, OrderSide::Buy, Some(bid_seq), bid_qty, bid_px)
            .unwrap();
        // Late cancel ack arrives AFTER full fill -> must be a clean no-op.
        eng.on_cancel_ack(15_050, OrderSide::Buy, Some(bid_seq))
            .unwrap();

        let m = eng.metrics();
        assert!((m.arc_confirmed_pos - bid_qty).abs() < 1e-9);
        assert_eq!(m.pending_hedge_count, 1);

        // Hedge MUST NOT dispatch before +330 ms (15_340).
        let before_delay = eng
            .on_book(
                15_300,
                book(99.98, 100.02, 5.0, 15_300),
                book(99.99, 100.01, 5.0, 15_300),
            )
            .unwrap();
        assert!(before_delay.hedge_dispatch.is_none());

        // At 15_340 (>= 15_010 + 330), hedge dispatches!
        let at_delay = eng
            .on_book(
                15_340,
                book(99.98, 100.02, 5.0, 15_340),
                book(99.99, 100.01, 5.0, 15_340),
            )
            .unwrap();
        let dispatch = at_delay
            .hedge_dispatch
            .expect("hedge must dispatch at +330 ms");
        assert_eq!(dispatch.side, OrderSide::Sell);
        assert!((dispatch.qty - bid_qty).abs() < 1e-9);
    }

    #[test]
    fn cost_per_million_circuit_breaker_and_usdg_divergence_halt_fail_closed() {
        let mut cfg = test_cfg();
        cfg.max_cost_per_million_usd = 5.0;
        cfg.min_cost_breaker_volume_usd = 100.0;
        let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();

        // Fill $200 on Arcus, hedge at a bad price costing $0.05 -> $250/M (> $5/M).
        eng.on_passive_fill(1_000, OrderSide::Buy, None, 2.0, 100.0)
            .unwrap();
        let step = eng
            .on_book(
                1_330,
                book(99.98, 100.02, 5.0, 1_330),
                book(99.975, 100.01, 5.0, 1_330),
            )
            .unwrap();
        let d = step.hedge_dispatch.unwrap();
        eng.on_hedge_complete(1_331, d.hedge_id, 2.0, 99.975, false)
            .unwrap();
        assert_eq!(eng.halt_reason(), Some(HaltReason::CostPerMillionBreached));

        // USDG/USDC peg > 30 bps halts immediately.
        let mut eng_peg = ArcusRhTurnoverEngine::new(test_cfg()).unwrap();
        eng_peg.on_usdg_usdc_peg(1_000, 0.9960).unwrap();
        assert_eq!(eng_peg.halt_reason(), Some(HaltReason::UsdgUsdcDivergence));
    }

    #[test]
    fn orphan_retry_bounded_and_consecutive_hedge_failures_halt() {
        let mut cfg = test_cfg();
        cfg.max_consecutive_hedge_failures = 2;
        cfg.max_orphan_retries = 2;
        let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();

        eng.on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
            .unwrap();
        // Failure 1 at 1_330 -> re-queued for 1_660.
        let d1 = eng
            .on_book(
                1_330,
                book(99.98, 100.02, 5.0, 1_330),
                book(99.99, 100.01, 5.0, 1_330),
            )
            .unwrap()
            .hedge_dispatch
            .unwrap();
        eng.on_hedge_complete(1_331, d1.hedge_id, 0.0, 0.0, true)
            .unwrap();
        assert!(!eng.is_halted());
        assert_eq!(eng.metrics().orphan_retries, 1);

        // Must wait +330 ms before retry.
        assert!(
            eng.on_book(
                1_600,
                book(99.98, 100.02, 5.0, 1_600),
                book(99.99, 100.01, 5.0, 1_600),
            )
            .unwrap()
            .hedge_dispatch
            .is_none()
        );

        // Failure 2 at 1_661 -> trips ConsecutiveHedgeFailures.
        let d2 = eng
            .on_book(
                1_661,
                book(99.98, 100.02, 5.0, 1_661),
                book(99.99, 100.01, 5.0, 1_661),
            )
            .unwrap()
            .hedge_dispatch
            .unwrap();
        eng.on_hedge_complete(1_662, d2.hedge_id, 0.0, 0.0, true)
            .unwrap();
        assert_eq!(
            eng.halt_reason(),
            Some(HaltReason::ConsecutiveHedgeFailures)
        );
    }

    #[test]
    fn replay_enforces_single_use_l1_depth_and_declared_end_ms() {
        let mut cfg = test_cfg();
        cfg.max_l1_depth_fraction = 0.5;
        cfg.declared_end_ms = Some(2_000);
        cfg.submit_rtt_ms = 50;
        cfg.hedge_delay_ms = 330;
        cfg.entry_edge_bps = -1.0; // zero-points negative-edge mode allowed

        let tape = vec![
            TurnoverReplayEvent::Bbo {
                now_ms: 1_000,
                arc_bid: 99.99,
                arc_ask: 100.01,
                arc_bid_sz: 2.0,
                arc_ask_sz: 2.0,
                arc_recv_ms: Some(1_000),
                rh_bid: 100.00,
                rh_ask: 100.01,
                rh_bid_sz: 2.0,
                rh_ask_sz: 2.0,
                rh_recv_ms: Some(1_000),
            },
            // Print hits our passive Bid at 1_100 -> fill 1.00, hedge due 1_430.
            TurnoverReplayEvent::ArcusTrade {
                now_ms: 1_100,
                price: 99.99,
                size: 5.0,
                is_buy_aggressor: Some(false),
                side: None,
            },
            // At 1_450 RH bid depth is 2.0 * 0.5 = 1.0 -> full hedge completes.
            TurnoverReplayEvent::Bbo {
                now_ms: 1_450,
                arc_bid: 99.99,
                arc_ask: 100.01,
                arc_bid_sz: 2.0,
                arc_ask_sz: 2.0,
                arc_recv_ms: Some(1_450),
                rh_bid: 100.00,
                rh_ask: 100.01,
                rh_bid_sz: 2.0,
                rh_ask_sz: 2.0,
                rh_recv_ms: Some(1_450),
            },
            // Past declared_end_ms -> strictly ignored.
            TurnoverReplayEvent::ArcusTrade {
                now_ms: 2_500,
                price: 99.99,
                size: 5.0,
                is_buy_aggressor: Some(false),
                side: None,
            },
        ];

        let rep = run_deterministic_replay(cfg, &tape, 0.0).unwrap();
        assert_eq!(rep.events_processed, 3);
        assert_eq!(rep.ignored_post_cutoff_events, 1);
        assert_eq!(rep.passive_fills, 1);
        assert_eq!(rep.hedges_completed, 1);
        assert!(rep.terminal_residual_notional_usd < 1e-9);
    }

    #[test]
    fn worst_case_exposure_reserves_both_legs_and_respects_tick_lot() {
        let mut cfg = test_cfg();
        cfg.clip_usd = 100.0;
        cfg.max_inventory_usd = 150.0;
        let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();

        // First quote places 1.00 lot (~$100) on Bid & Ask (within $150 max_inventory_usd).
        let s1 = eng
            .on_book(
                10_000,
                book(99.98, 100.02, 5.0, 10_000),
                book(99.99, 100.01, 5.0, 10_000),
            )
            .unwrap();
        assert_eq!(s1.quote_action_len, 2);
        let (wl, ws) = eng.arc_worst_case_bounds();
        assert!(wl <= 1.50 + 1e-9);
        assert!(ws >= -1.50 - 1e-9);

        // Fill 1.00 on Buy -> Arcus confirmed=+1.00, pending RH Sell hedge=-1.00.
        // Remaining room for additional Buy is only ~0.50 ($50), capped by both legs.
        eng.on_passive_fill(10_050, OrderSide::Buy, Some(1), 1.0, 99.99)
            .unwrap();
        let s2 = eng
            .on_book(
                10_100,
                book(99.98, 100.02, 5.0, 10_100),
                book(99.99, 100.01, 5.0, 10_100),
            )
            .unwrap();
        for act in s2.quote_slice().iter().flatten() {
            if let QuoteActionKind::PlacePostOnly {
                side: OrderSide::Buy,
                price,
                qty,
                ..
            } = *act
            {
                assert!(price < 100.02);
                assert!(
                    (qty - 0.50).abs() < 1e-9,
                    "expected capped qty 0.50, got {qty}"
                );
            }
        }
        let (wl2, _) = eng.arc_worst_case_bounds();
        let (_, rh_ws2) = eng.rh_worst_case_bounds();
        assert!(wl2 <= 1.50 + 1e-9);
        assert!(rh_ws2 >= -1.50 - 1e-9);
    }

    #[test]
    fn daily_loss_limit_and_strict_through_prob_replay_work() {
        let mut cfg = test_cfg();
        cfg.max_daily_loss_usd = 2.0;
        let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();
        eng.on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
            .unwrap();
        // Adverse move drops mark to 97.50 -> unrealized loss -$2.50 < -$2.00 limit.
        let step = eng
            .on_book(
                1_100,
                book(97.49, 97.51, 5.0, 1_100),
                book(97.49, 97.51, 5.0, 1_100),
            )
            .unwrap();
        assert!(eng.is_halted());
        assert_eq!(eng.halt_reason(), Some(HaltReason::DailyLossLimit));
        assert!(step.quote_action_len == 0);

        // strict_through_prob = 1.0 fills passive resting Bid when Arcus ask drops below it.
        let mut rcfg = test_cfg();
        rcfg.submit_rtt_ms = 10;
        rcfg.hedge_delay_ms = 330;
        let tape = vec![
            TurnoverReplayEvent::Bbo {
                now_ms: 1_000,
                arc_bid: 99.98,
                arc_ask: 100.02,
                arc_bid_sz: 5.0,
                arc_ask_sz: 5.0,
                arc_recv_ms: None,
                rh_bid: 99.99,
                rh_ask: 100.01,
                rh_bid_sz: 5.0,
                rh_ask_sz: 5.0,
                rh_recv_ms: None,
            },
            // Arcus ask drops through our passive Bid (~99.99) -> strict-through fill!
            TurnoverReplayEvent::Bbo {
                now_ms: 1_050,
                arc_bid: 99.95,
                arc_ask: 99.97,
                arc_bid_sz: 5.0,
                arc_ask_sz: 5.0,
                arc_recv_ms: None,
                rh_bid: 99.96,
                rh_ask: 99.98,
                rh_bid_sz: 5.0,
                rh_ask_sz: 5.0,
                rh_recv_ms: None,
            },
            // Hedge executes at >= 1_380.
            TurnoverReplayEvent::Bbo {
                now_ms: 1_400,
                arc_bid: 99.95,
                arc_ask: 99.97,
                arc_bid_sz: 5.0,
                arc_ask_sz: 5.0,
                arc_recv_ms: None,
                rh_bid: 99.96,
                rh_ask: 99.98,
                rh_bid_sz: 5.0,
                rh_ask_sz: 5.0,
                rh_recv_ms: None,
            },
        ];
        let rep = run_deterministic_replay(rcfg, &tape, 1.0).unwrap();
        assert!(rep.passive_fills >= 1);
        assert_eq!(rep.hedges_completed, rep.passive_fills);
    }

    #[test]
    fn p0_24_event_parity_fixture_matches_python_reference() {
        let t0: u64 = 1_700_000_000_000;
        let cfg = ArcusRhTurnoverConfig {
            symbol: "NVDA".to_owned(),
            arcus_symbol: "NVDA-USD".to_owned(),
            tick_size: 0.01,
            lot_size: 0.01,
            min_order_size: 0.01,
            min_notional_usd: 10.0,
            clip_usd: 100.0,
            max_inventory_usd: 300.0,
            entry_edge_bps: -0.5,
            inventory_skew_bps: 0.0,
            lead_beta: 0.0,
            microprice_alpha_weight: 0.0,
            basis_ewma_tau_ms: 3_600_000.0,
            max_book_age_ms: 5_000,
            queue_ahead_fraction: 0.5,
            submit_rtt_ms: 50,
            cancel_rtt_ms: 100,
            hedge_delay_ms: 330,
            max_orphan_retries: 5,
            max_l1_depth_fraction: 1.0,
            max_improve_ticks: 0,
            requote_threshold_ticks: 0,
            arcus_maker_fee_bps: 0.0,
            rh_taker_fee_bps: 0.0,
            fx_drag_bps: 0.0,
            warmup_ms: 100,
            terminal_drain_ms: Some(500),
            declared_end_ms: Some(t0 + 10_000),
            ..Default::default()
        };

        let ab = |dt: u64, bid: f64, bsz: f64, ask: f64, asz: f64| TurnoverReplayEvent::ArcusBook {
            now_ms: t0 + dt,
            bid,
            ask,
            bid_sz: bsz,
            ask_sz: asz,
            recv_ms: Some(t0 + dt),
        };
        let hb = |dt: u64, bid: f64, bsz: f64, ask: f64, asz: f64| TurnoverReplayEvent::HedgeBook {
            now_ms: t0 + dt,
            bid,
            ask,
            bid_sz: bsz,
            ask_sz: asz,
            recv_ms: Some(t0 + dt),
        };
        let tr = |dt: u64, side: &str, price: f64, size: f64| TurnoverReplayEvent::ArcusTrade {
            now_ms: t0 + dt,
            price,
            size,
            is_buy_aggressor: None,
            side: Some(side.to_owned()),
        };

        let tape = vec![
            ab(0, 99.99, 4.0, 100.01, 4.0),
            hb(0, 99.99, 4.0, 100.01, 4.0),
            ab(200, 99.99, 4.0, 100.01, 4.0),
            hb(200, 99.99, 4.0, 100.01, 4.0),
            tr(300, "SELL", 99.99, 2.5),
            hb(400, 99.98, 0.30, 100.00, 4.0),
            ab(650, 99.97, 4.0, 99.99, 4.0),
            tr(700, "BUY", 100.01, 3.0),
            ab(1000, 99.97, 4.0, 99.99, 4.0),
            hb(1100, 99.98, 2.0, 100.00, 2.0),
            ab(1400, 99.97, 4.0, 99.99, 4.0),
            hb(2000, 99.97, 5.0, 99.99, 5.0),
            ab(2000, 99.97, 2.0, 99.99, 2.0),
            tr(2100, "SELL", 99.97, 3.0),
            ab(7500, 99.98, 4.0, 100.00, 4.0),
            hb(7900, 99.98, 5.0, 100.00, 5.0),
            ab(8300, 99.98, 4.0, 100.00, 4.0),
            hb(9600, 99.98, 5.0, 100.00, 5.0),
            ab(9600, 99.98, 2.0, 100.00, 2.0),
            tr(9700, "BUY", 100.00, 3.0),
            ab(9950, 99.99, 4.0, 100.01, 4.0),
            hb(9950, 99.99, 4.0, 100.01, 4.0),
            ab(10050, 105.00, 10.0, 105.02, 10.0),
            tr(10050, "BUY", 105.02, 5.0),
        ];

        let rep = run_deterministic_replay(cfg, &tape, 0.0).unwrap();
        assert_eq!(rep.ignored_post_cutoff_events, 2);
        // Active quoting slots match `orders_placed - cancels_sent == 2` (exact fill/hedge/PnL parity).
        assert_eq!(rep.orders_placed - rep.cancels_sent, 2, "rep={rep:?}");
        assert_eq!(rep.passive_fills, 4, "rep={rep:?}");
        assert_eq!(rep.hedges_completed, 4, "rep={rep:?}");
        assert_eq!(rep.cancel_in_flight_fills, 1, "rep={rep:?}");
        assert_eq!(rep.orphan_events, 1, "rep={rep:?}");
        assert_eq!(rep.orphan_retries, 4, "rep={rep:?}");
        assert_eq!(rep.depth_clipped_hedges, 2, "rep={rep:?}");
        assert_eq!(rep.stale_hedge_blocks, 2, "rep={rep:?}");
        assert_eq!(rep.terminal_pending_hedges, 1, "rep={rep:?}");
        assert!(
            (rep.arcus_volume_usd - 298.9749).abs() < 1e-6,
            "arc_vol={}",
            rep.arcus_volume_usd
        );
        assert!(
            (rep.rh_volume_usd - 248.97).abs() < 1e-6,
            "rh_vol={}",
            rep.rh_volume_usd
        );
        assert!(
            (rep.combined_volume_usd - 547.9449).abs() < 1e-6,
            "comb={}",
            rep.combined_volume_usd
        );
        assert!(
            (rep.arcus_spread_capture_usd - 0.0497).abs() < 1e-6,
            "spr={}",
            rep.arcus_spread_capture_usd
        );
        assert!(
            (rep.arcus_adverse_usd - 0.001).abs() < 1e-6,
            "adv={}",
            rep.arcus_adverse_usd
        );
        assert!(
            (rep.rh_hedge_slip_usd - (-0.0358)).abs() < 1e-6,
            "slip={}",
            rep.rh_hedge_slip_usd
        );
        assert!(
            rep.residual_drain_usd.abs() < 1e-9,
            "drain={}",
            rep.residual_drain_usd
        );
        assert!(
            (rep.mtm_incl_residual_pnl_usd - 0.0149).abs() < 1e-6,
            "net={}",
            rep.mtm_incl_residual_pnl_usd
        );
        assert!(
            rep.conservation_error_usd < 1e-9,
            "cons={}",
            rep.conservation_error_usd
        );
    }

    fn temp_journal_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("arht_strat_{nanos}_{tag}.ndjson"))
    }

    #[test]
    fn shm_required_and_cancel_lease_policies_validated() {
        let mut cfg = test_cfg();
        cfg.shm_enabled = false;
        assert!(cfg.validate().is_ok()); // allowed for --replay
        assert!(cfg.validate_shm_required().is_err());

        cfg.shm_enabled = true;
        assert!(cfg.validate_shm_required().is_ok());

        // 60/25/15 economy CancelLease policy supported
        cfg.cancel_lease_lifetime_secs = 60;
        cfg.cancel_lease_refresh_after_secs = 25;
        cfg.cancel_lease_stop_before_expiry_secs = 15;
        assert!(cfg.validate_shm_required().is_ok());

        // Invalid: refresh + stop_before >= lifetime
        cfg.cancel_lease_refresh_after_secs = 45;
        cfg.cancel_lease_stop_before_expiry_secs = 15;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn post_202_cancel_order_not_found_stays_pending_until_open_and_confirmed() {
        let mut oms = ArcusMakerOms::new();
        let cid = format_arcus_client_id(1, 7).unwrap();
        assert_eq!(cid.len(), 19);
        assert_eq!(cid, "a-0001-000000000007");

        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 7,
            side: OrderSide::Buy,
            client_id: cid.clone(),
            intent_id: cid.clone(),
            price: 100.0,
            qty: 1.0,
            now_ms: 1_000,
        });
        assert_eq!(oms.get(7).unwrap().state, MakerOrderState::PendingCreate);

        oms.on_place_receipt(7, 202, Some("ord-77".to_owned()), "ACK");
        assert_eq!(
            oms.get(7).unwrap().state,
            MakerOrderState::GatewayAccepted202
        );

        // Request cancel while still 202 (not yet confirmed Open), then receive ORDER_NOT_FOUND.
        oms.request_cancel(7, 1_050);
        oms.on_cancel_response(7, &CancelRpcOutcome::OrderNotFound, 1_060);
        assert_eq!(oms.get(7).unwrap().state, MakerOrderState::PendingCancel);

        // /v1/order returns None (still queuing in gateway) -> MUST stay PendingCancel and ask
        // order history; no history row is not evidence either.
        assert_eq!(
            oms.evaluate_reconciliation(7, DirectLookup::NotFound, false),
            ReconcileOrderAction::NeedsHistoryLookup
        );
        assert!(matches!(
            oms.evaluate_history(7, HistoryLookup::NotFound),
            ReconcileOrderAction::Unresolved { .. }
        ));
        assert_eq!(oms.get(7).unwrap().state, MakerOrderState::PendingCancel);

        // /v1/order now returns OPEN -> NeedsCancelRetry!
        let snap_open = VenueOrderSnapshot {
            order_id: "ord-77".to_owned(),
            client_id: Some(cid.clone()),
            status: "OPEN".to_owned(),
            remaining_qty: 1.0,
            filled_qty: Some(0.0),
        };
        assert_eq!(
            oms.evaluate_reconciliation(7, DirectLookup::Found(&snap_open), true),
            ReconcileOrderAction::NeedsCancelRetry
        );

        // A `200` cancel body is an acknowledgement, not release evidence.
        oms.on_cancel_response(
            7,
            &CancelRpcOutcome::GatewayTerminal {
                status: "CANCELED".to_owned(),
            },
            1_100,
        );
        assert_eq!(oms.get(7).unwrap().state, MakerOrderState::PendingCancel);

        // The WS terminal update with nothing filled releases it.
        let released = oms
            .on_venue_terminal(7, "CANCELED", Some(0.0), 1_200)
            .expect("unfilled cancel releases");
        assert_eq!(released.terminal_status.as_deref(), Some("canceled"));
        assert!(oms.is_empty());
    }

    #[test]
    fn venue_terminal_with_unapplied_partial_fill_keeps_reservation_until_fill_applies() {
        let mut oms = ArcusMakerOms::new();
        let cid = format_arcus_client_id(1, 8).unwrap();
        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 8,
            side: OrderSide::Sell,
            client_id: cid.clone(),
            intent_id: cid.clone(),
            price: 100.0,
            qty: 1.0,
            now_ms: 1_000,
        });
        oms.on_place_receipt(8, 200, Some("ord-88".to_owned()), "OPEN");
        oms.request_cancel(8, 1_100);

        // A `200` cancel body says FILLED: fill evidence only, the order stays reserved.
        oms.on_cancel_response(
            8,
            &CancelRpcOutcome::GatewayTerminal {
                status: "FILLED".to_owned(),
            },
            1_150,
        );
        let ord = oms.get(8).expect("FILLED cancel body must not release");
        assert!(ord.has_unapplied_venue_fill());
        assert_eq!(ord.venue_filled_at_ms, Some(1_150));

        // WS CANCELED after a 0.4 partial fill the engine has not seen: keep the reservation.
        assert!(
            oms.on_venue_terminal(8, "CANCELED", Some(0.4), 1_200)
                .is_none()
        );
        // The FILLED report is not lowered by a later, smaller terminal quantity.
        assert!((oms.get(8).unwrap().unapplied_venue_fill_qty() - 1.0).abs() < 1e-12);

        // REST evidence (`/v1/order` CANCELED, filled 0.4) cannot release while fills are missing.
        let snap = VenueOrderSnapshot {
            order_id: "ord-88".to_owned(),
            client_id: Some(cid.clone()),
            status: "CANCELED".to_owned(),
            remaining_qty: 0.6,
            filled_qty: Some(0.4),
        };
        assert_eq!(
            oms.evaluate_reconciliation(8, DirectLookup::Found(&snap), false),
            ReconcileOrderAction::Terminal {
                status: "canceled".to_owned(),
                venue_filled_qty: Some(0.4),
            }
        );
        // A 404 afterwards keeps the earlier terminal status.
        assert_eq!(
            oms.evaluate_reconciliation(8, DirectLookup::NotFound, false),
            ReconcileOrderAction::Terminal {
                status: "canceled".to_owned(),
                venue_filled_qty: None,
            }
        );

        // Applying the full reported quantity releases the order through the fill path.
        assert!(oms.on_fill_observed(Some(&cid), None, 0.4).is_none());
        let released = oms
            .on_fill_observed(Some(&cid), None, 0.6)
            .expect("fill covering the venue report releases");
        assert!((released.applied_fill_qty() - 1.0).abs() < 1e-12);
        assert!(oms.is_empty());
    }

    #[test]
    fn absence_from_open_orders_is_terminal_only_after_a_direct_lookup() {
        let mut oms = ArcusMakerOms::new();
        let cid = format_arcus_client_id(1, 11).unwrap();
        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 11,
            side: OrderSide::Buy,
            client_id: cid.clone(),
            intent_id: cid,
            price: 100.0,
            qty: 1.0,
            now_ms: 1_000,
        });
        oms.on_place_receipt(11, 200, Some("ord-11".to_owned()), "OPEN");
        oms.request_cancel(11, 1_100);

        // No `/v1/order/{id}` lookup: absence from openOrders proves nothing, ask history.
        assert_eq!(
            oms.evaluate_reconciliation(11, DirectLookup::Skipped, false),
            ReconcileOrderAction::NeedsHistoryLookup
        );
        // The venue still has the order mid-cancel: it exists, so it is not gone.
        let pending = VenueOrderSnapshot {
            order_id: "ord-11".to_owned(),
            client_id: None,
            status: "CANCEL_PENDING".to_owned(),
            remaining_qty: 1.0,
            filled_qty: Some(0.0),
        };
        assert_eq!(
            oms.evaluate_reconciliation(11, DirectLookup::Found(&pending), false),
            ReconcileOrderAction::NoChange
        );
        // Asked and not found: a 404 plus absence is not terminal evidence either.
        assert_eq!(
            oms.evaluate_reconciliation(11, DirectLookup::NotFound, false),
            ReconcileOrderAction::NeedsHistoryLookup
        );
        // History has no row: unresolved, reservation kept, counted toward the halt.
        assert!(matches!(
            oms.evaluate_history(11, HistoryLookup::NotFound),
            ReconcileOrderAction::Unresolved { .. }
        ));
        for round in 1..=MAX_UNRESOLVED_EVIDENCE_ROUNDS {
            assert_eq!(
                oms.record_unresolved_round(11, u64::from(round) * 1_000),
                round
            );
        }
        assert_eq!(oms.get(11).unwrap().state, MakerOrderState::PendingCancel);
        // A terminal history row is evidence, carrying its own fill quantity.
        let row = VenueOrderSnapshot {
            order_id: "ord-11".to_owned(),
            client_id: Some(format_arcus_client_id(1, 11).unwrap()),
            status: "CANCELED".to_owned(),
            remaining_qty: 0.7,
            filled_qty: Some(0.3),
        };
        assert_eq!(
            oms.evaluate_history(11, HistoryLookup::Found(&row)),
            ReconcileOrderAction::Terminal {
                status: "canceled".to_owned(),
                venue_filled_qty: Some(0.3),
            }
        );
    }

    #[test]
    fn documented_status_enum_drives_terminal_and_unknown_status_is_unresolved() {
        // docs.arcus.xyz order-status enum: LIQUIDATED / ADL close an order; EXPIRED is a
        // rejection reason (reported as REJECTED) and ERROR has no documented lifecycle.
        for st in [
            "FILLED",
            "canceled",
            "MARGIN_CANCELED",
            "REJECTED",
            "LIQUIDATED",
            "ADL",
        ] {
            assert!(is_terminal_order_status(st), "{st}");
        }
        for st in [
            "EXPIRED",
            "CANCELLED",
            "ERROR",
            "CANCEL_PENDING",
            "ACK",
            "OPEN",
        ] {
            assert!(!is_terminal_order_status(st), "{st}");
        }
        assert!(is_known_intermediate_order_status("cancel_acknowledged"));
        assert!(!is_known_intermediate_order_status("ERROR"));

        let mut oms = ArcusMakerOms::new();
        let cid = format_arcus_client_id(1, 12).unwrap();
        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 12,
            side: OrderSide::Sell,
            client_id: cid.clone(),
            intent_id: cid,
            price: 100.0,
            qty: 1.0,
            now_ms: 1_000,
        });
        oms.on_place_receipt(12, 200, Some("ord-12".to_owned()), "OPEN");
        oms.request_cancel(12, 1_100);
        let err_row = VenueOrderSnapshot {
            order_id: "ord-12".to_owned(),
            client_id: None,
            status: "ERROR".to_owned(),
            remaining_qty: 1.0,
            filled_qty: Some(0.0),
        };
        assert!(matches!(
            oms.evaluate_reconciliation(12, DirectLookup::Found(&err_row), false),
            ReconcileOrderAction::Unresolved { .. }
        ));
        let liq_row = VenueOrderSnapshot {
            status: "LIQUIDATED".to_owned(),
            ..err_row
        };
        assert!(matches!(
            oms.evaluate_reconciliation(12, DirectLookup::Found(&liq_row), false),
            ReconcileOrderAction::Terminal { .. }
        ));
    }

    #[test]
    fn sub_lot_and_sub_minimum_hedges_are_carried_never_dispatched_as_zero() {
        let mut cfg = test_cfg();
        cfg.lot_size = 0.01;
        cfg.min_order_size = 0.05;
        let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();
        // 0.004 is below one lot and 0.03 below the minimum: nothing may be dispatched yet,
        // but both stay in worst-case RH exposure.
        eng.on_passive_fill(1_000, OrderSide::Buy, None, 0.004, 100.0)
            .unwrap();
        eng.on_passive_fill(1_001, OrderSide::Buy, None, 0.03, 100.0)
            .unwrap();
        assert_eq!(eng.metrics().pending_hedge_count, 0);
        assert!((eng.metrics().hedge_residual_qty + 0.034).abs() < 1e-12);
        assert!((eng.pending_hedge_net_qty() + 0.034).abs() < 1e-12);
        assert!((eng.rh_worst_case_bounds().1 + 0.034).abs() < 1e-12);
        assert!(
            eng.on_book(
                1_400,
                book(99.98, 100.02, 5.0, 1_400),
                book(99.99, 100.01, 5.0, 1_400),
            )
            .unwrap()
            .hedge_dispatch
            .is_none(),
            "a hedge below min_order_size must never be sent"
        );
        // The next fill lifts the total over the minimum: one hedge of the lot-rounded total,
        // with only the sub-lot remainder carried.
        eng.on_passive_fill(1_500, OrderSide::Buy, None, 0.02, 100.0)
            .unwrap();
        let d = eng
            .on_book(
                1_900,
                book(99.98, 100.02, 5.0, 1_900),
                book(99.99, 100.01, 5.0, 1_900),
            )
            .unwrap()
            .hedge_dispatch
            .expect("combined residual hedge");
        assert_eq!(d.side, OrderSide::Sell);
        assert!((d.qty - 0.05).abs() < 1e-12, "qty={}", d.qty);
        assert!((eng.metrics().hedge_residual_qty + 0.004).abs() < 1e-12);

        // A partial IOC fill leaving less than one lot: the remainder is carried, not retried
        // as a zero-size IOC, and not counted as a hedge failure.
        eng.on_hedge_complete(1_901, d.hedge_id, 0.045, 99.99, false)
            .unwrap();
        assert_eq!(eng.metrics().consecutive_hedge_failures, 0);
        assert_eq!(eng.metrics().pending_hedge_count, 0);
        assert!((eng.metrics().hedge_residual_qty + 0.009).abs() < 1e-12);
        let m = eng.metrics();
        assert!(
            (m.net_unhedged_pos + eng.pending_hedge_net_qty()).abs() < 1e-12,
            "every unhedged unit is accounted for"
        );
        assert!(!eng.is_halted());
    }

    #[test]
    fn net_unhedged_limit_halts_and_is_validated() {
        let mut cfg = test_cfg();
        cfg.max_net_unhedged_usd = Some(50.0);
        cfg.validate().unwrap();
        assert_eq!(cfg.effective_max_net_unhedged_usd(), 50.0);
        let mut eng = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        eng.on_book(
            1_000,
            book(99.98, 100.02, 5.0, 1_000),
            book(99.99, 100.01, 5.0, 1_000),
        )
        .unwrap();
        // Venue reconciliation adopts positions the engine never hedged: 0.6 * $100 = $60.
        eng.reconcile_positions(1_100, 0.6, 0.0).unwrap();
        eng.on_book(
            1_200,
            book(99.98, 100.02, 5.0, 1_200),
            book(99.99, 100.01, 5.0, 1_200),
        )
        .unwrap();
        assert_eq!(eng.halt_reason(), Some(HaltReason::NetUnhedgedLimit));

        for bad in [0.0, -1.0, f64::NAN, cfg.max_inventory_usd + 1.0] {
            let mut c = test_cfg();
            c.max_net_unhedged_usd = Some(bad);
            assert!(c.validate().is_err(), "{bad}");
        }
        let mut c = test_cfg();
        c.max_net_unhedged_usd = None;
        assert_eq!(
            c.effective_max_net_unhedged_usd(),
            c.max_orphan_notional_usd
        );
    }

    #[test]
    fn venue_terminal_partial_fill_releases_once_reported_quantity_is_applied() {
        let mut oms = ArcusMakerOms::new();
        let cid = format_arcus_client_id(1, 9).unwrap();
        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 9,
            side: OrderSide::Buy,
            client_id: cid.clone(),
            intent_id: cid.clone(),
            price: 100.0,
            qty: 1.0,
            now_ms: 1_000,
        });
        oms.on_place_receipt(9, 200, Some("ord-99".to_owned()), "OPEN");

        // Terminal before the fill: reserved and due immediately.
        assert!(
            oms.on_venue_terminal(9, "MARGIN_CANCELED", Some(0.3), 0)
                .is_none()
        );
        assert_eq!(oms.due_reconcile_seqs(1, true), vec![9]);

        // The 0.3 fill accounts for the report; the remaining 0.7 was never filled.
        let released = oms
            .on_fill_observed(Some(&cid), None, 0.3)
            .expect("terminal order releases once its reported fill applies");
        assert_eq!(released.terminal_status.as_deref(), Some("margin_canceled"));
        assert!((released.applied_fill_qty() - 0.3).abs() < 1e-12);

        // Fill before the terminal update: the terminal update releases directly.
        let cid2 = format_arcus_client_id(1, 10).unwrap();
        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 10,
            side: OrderSide::Buy,
            client_id: cid2.clone(),
            intent_id: cid2.clone(),
            price: 100.0,
            qty: 1.0,
            now_ms: 1_000,
        });
        assert!(oms.on_fill_observed(Some(&cid2), None, 0.5).is_none());
        assert!(
            oms.on_venue_terminal(10, "CANCELED", Some(0.5), 2_000)
                .is_some()
        );
        assert!(oms.is_empty());
        assert!(is_terminal_order_status("margin_canceled"));
        assert!(!is_terminal_order_status("CANCEL_PENDING"));
    }

    fn remove_journal_files(jpath: &Path) {
        let _ = fs::remove_file(jpath);
        let _ = fs::remove_file(crate::execution::epoch_sidecar_path(jpath));
    }

    #[test]
    fn unpaired_session_start_blocks_restart_even_without_unverified_record() {
        let jpath = temp_journal_path("unpaired_session");
        let mut j = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        assert_eq!(j.session_epoch(), 1);
        let cfg = test_cfg();
        j.append(&turnover_session_start_record(&cfg, j.session_epoch(), 1_000).unwrap())
            .unwrap();
        drop(j);

        // No ShutdownUnverified and no CleanShutdown (simulates SIGKILL / early ? bypass)
        let err = ExecutionJournal::check_clean_restart(&jpath).unwrap_err();
        assert!(
            err.to_string().contains("unpaired SessionStart"),
            "err={err}"
        );
        remove_journal_files(&jpath);
    }

    #[test]
    fn persisted_epoch_prevents_cid_collision_and_202_stays_unresolved() {
        let jpath = temp_journal_path("epoch_and_202");

        // Session 1: clean start + 202 accepted + later resolved terminal + clean shutdown.
        let mut j1 = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        assert_eq!(j1.session_epoch(), 1);
        let cid1 = format_arcus_client_id(j1.session_epoch(), 1).unwrap();
        assert_eq!(cid1, "a-0001-000000000001");
        assert_eq!(cid1.len(), 19);

        let cfg = test_cfg();
        j1.append(&turnover_session_start_record(&cfg, 1, 1_000).unwrap())
            .unwrap();
        j1.append(
            &turnover_intent_open_record(TurnoverIntentOpenInput {
                intent_id: &cid1,
                venue: ARCUS_JOURNAL_VENUE,
                market_id: 1,
                kind: "arcus_alo_maker",
                side: OrderSide::Buy,
                qty: 1.0,
                price: 100.0,
                journal_ms: 1_001,
            })
            .unwrap(),
        )
        .unwrap();
        j1.append(
            &turnover_intent_accepted_record(
                &cid1,
                Some("oid-1".to_owned()),
                202,
                "ACK".to_owned(),
                1_002,
            )
            .unwrap(),
        )
        .unwrap();
        // While only IntentAccepted202 exists (no IntentTerminal), restart MUST fail!
        let err = ExecutionJournal::check_clean_restart(&jpath).unwrap_err();
        assert!(err.to_string().contains("unresolved intents"), "err={err}");

        j1.append(
            &turnover_intent_terminal_record(TurnoverIntentTerminalInput {
                intent_id: &cid1,
                order_id: Some("oid-1".to_owned()),
                status: "canceled",
                filled_qty: 0.0,
                avg_px: 100.0,
                arc_pos: 0.0,
                rh_pos: 0.0,
                journal_ms: 1_010,
            })
            .unwrap(),
        )
        .unwrap();
        j1.write_clean_shutdown(journal_ns_from_ms(1_020).unwrap())
            .unwrap();
        drop(j1);

        // Session 2: monotonic epoch increments to 2 -> clientId differs from session 1 even at seq=1!
        let j2 = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        assert_eq!(j2.session_epoch(), 2);
        let cid2 = format_arcus_client_id(j2.session_epoch(), 1).unwrap();
        assert_eq!(cid2, "a-0002-000000000001");
        assert_ne!(cid1, cid2);
        drop(j2);

        remove_journal_files(&jpath);
    }

    #[test]
    fn format_arcus_client_id_matches_shared_arcus_client_order_id() {
        for (epoch, seq) in [
            (0_u16, 0_u64),
            (1, 1),
            (0x00ab, 0x0123_4567_89ab),
            (u16::MAX, 0xFFFF_FFFF_FFFF),
        ] {
            let local = format_arcus_client_id(epoch, seq).unwrap();
            let shared = crate::execution::ArcusClientOrderId::format(epoch, seq).unwrap();
            assert_eq!(
                local.as_bytes(),
                shared.as_str().as_bytes(),
                "{epoch}/{seq}"
            );
        }
        assert!(format_arcus_client_id(1, 1 << 48).is_err());
        assert!(crate::execution::ArcusClientOrderId::format(1, 1 << 48).is_err());
    }

    #[test]
    fn not_sent_intent_resolves_and_allows_clean_restart() {
        let jpath = temp_journal_path("not_sent");
        let mut j = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let cfg = test_cfg();
        j.append(&turnover_session_start_record(&cfg, j.session_epoch(), 1_000).unwrap())
            .unwrap();
        let cid = format_arcus_client_id(j.session_epoch(), 3).unwrap();
        j.append(
            &turnover_intent_open_record(TurnoverIntentOpenInput {
                intent_id: &cid,
                venue: ARCUS_JOURNAL_VENUE,
                market_id: 1,
                kind: "arcus_alo_maker",
                side: OrderSide::Sell,
                qty: 0.5,
                price: 101.25,
                journal_ms: 1_001,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(j.is_unresolved(&cid));
        j.append(&turnover_intent_not_sent_record(&cid, "rejected".to_owned(), 1_002).unwrap())
            .unwrap();
        assert!(!j.is_unresolved(&cid));
        assert_eq!(j.unresolved_count(), 0);
        j.write_clean_shutdown(journal_ns_from_ms(1_003).unwrap())
            .unwrap();
        drop(j);

        let raw = fs::read_to_string(&jpath).unwrap();
        assert!(
            raw.contains("\"event\":\"intent_cancelled_locally\""),
            "{raw}"
        );
        let summary = ExecutionJournal::check_clean_restart(&jpath).unwrap();
        assert_eq!(summary.next_session_epoch, 2);
        remove_journal_files(&jpath);
    }

    #[test]
    fn turnover_records_round_trip_audit_fields() {
        let cfg = test_cfg();
        let start = turnover_session_start_record(&cfg, 7, 1_234).unwrap();
        let ExecutionJournalRecord::SessionStart {
            session_epoch,
            symbol,
            journal_ns,
            context: Some(ctx),
            ..
        } = &start
        else {
            panic!("expected SessionStart with context: {start:?}");
        };
        assert_eq!(*session_epoch, 7);
        assert_eq!(symbol, &cfg.symbol);
        assert_eq!(*journal_ns, JournalNs(1_234_000_000));
        assert_eq!(ctx.network, cfg.network);
        assert_eq!(ctx.arcus_symbol, cfg.arcus_symbol);
        assert_eq!(ctx.lighter_rh_market_id, cfg.lighter_rh_market_id);
        assert_eq!(ctx.dry_run, cfg.dry_run);
        assert_eq!(ctx.live_enabled, cfg.live_enabled);

        let terminal = turnover_intent_terminal_record(TurnoverIntentTerminalInput {
            intent_id: "rh-0007-00000000000a",
            order_id: None,
            status: "completed",
            filled_qty: 0.3,
            avg_px: 123.456_789,
            arc_pos: -0.1,
            rh_pos: 0.30000000000000004,
            journal_ms: 2_000,
        })
        .unwrap();
        let unverified = ExecutionJournalRecord::ShutdownUnverified {
            session_epoch: 7,
            reason: "HTTP 429".to_owned(),
            unresolved_count: 2,
            journal_ns: journal_ns_from_ms(3_000).unwrap(),
            positions: Some(turnover_shutdown_audit(Some(1), None, Some(0.25), None)),
        };
        let accepted =
            turnover_intent_accepted_record("a-0007-000000000001", None, 200, "OK".into(), 1)
                .unwrap();
        for record in [&start, &terminal, &unverified, &accepted] {
            let line = serde_json::to_string(record).unwrap();
            let back: ExecutionJournalRecord = serde_json::from_str(&line).unwrap();
            assert_eq!(&back, record, "{line}");
        }

        let v: serde_json::Value = serde_json::to_value(&terminal).unwrap();
        assert_eq!(v["event"], "intent_terminal");
        assert_eq!(v["filled_qty"], "0.3");
        assert_eq!(v["avg_price"], "123.456789");
        assert_eq!(v["positions"]["arc_pos"], "-0.1");
        // Shortest round-trip Display keeps the exact f64.
        assert_eq!(v["positions"]["rh_pos"], "0.30000000000000004");
        assert_eq!(
            v["positions"]["rh_pos"]
                .as_str()
                .unwrap()
                .parse::<f64>()
                .unwrap(),
            0.30000000000000004
        );

        let v: serde_json::Value = serde_json::to_value(&unverified).unwrap();
        assert_eq!(v["unresolved_count"], 2);
        assert_eq!(v["positions"]["open_orders_arcus"], 1);
        assert_eq!(v["positions"]["arc_pos"], "0.25");
        // Unobserved values stay absent (unknown), never zero.
        assert!(v["positions"].get("open_orders_rh").is_none());
        assert!(v["positions"].get("rh_pos").is_none());

        let v: serde_json::Value = serde_json::to_value(&accepted).unwrap();
        assert_eq!(v["http_status"], 200);
        assert_eq!(v["status"], "OK");
        assert!(journal_ns_from_ms(u64::MAX).is_err());
    }

    #[test]
    fn legacy_turnover_journal_lines_fail_closed() {
        // Former private TurnoverJournal formats are not readable by ExecutionJournal:
        // any such line must refuse restart instead of being silently skipped.
        let legacy = [
            r#"{"event":"session_start","session_epoch":1,"network":"mainnet","symbol":"NVDA","arcus_symbol":"NVDA-USD","lighter_rh_market_id":15,"dry_run":false,"live_enabled":true,"journal_ms":1000}"#,
            r#"{"event":"intent_open","intent_id":"a-0001-000000000001","kind":"arcus_alo_maker","side":"buy","qty":1.0,"price":100.0,"journal_ms":1001}"#,
            r#"{"event":"intent_not_sent","intent_id":"a-0001-000000000001","reason":"x","journal_ms":1002}"#,
            r#"{"event":"clean_shutdown","journal_ms":1003}"#,
        ];
        for (i, line) in legacy.iter().enumerate() {
            let jpath = temp_journal_path(&format!("legacy_{i}"));
            fs::write(&jpath, format!("{line}\n")).unwrap();
            let err = ExecutionJournal::check_clean_restart(&jpath).unwrap_err();
            assert!(
                format!("{err:#}").contains("corrupt journal"),
                "{i}: {err:#}"
            );
            assert!(ExecutionJournal::open_and_check_restart(&jpath).is_err());
            remove_journal_files(&jpath);
        }
    }

    #[test]
    fn live_mode_avoids_double_330ms_delay_and_60s_reconciled_cost_breaker_uses_real_fills() {
        let mut cfg = test_cfg();
        cfg.hedge_delay_ms = 330;
        cfg.rh_speedbump_ms = 300;
        cfg.submit_rtt_ms = 50;
        cfg.max_cost_per_million_usd = 5.0;
        cfg.min_cost_breaker_volume_usd = 100.0;
        cfg.cost_breaker_eval_interval_ms = 60_000;

        let mut eng = ArcusRhTurnoverEngine::new_live(cfg).unwrap();
        assert_eq!(eng.effective_pre_send_hedge_delay_ms(), 0);

        // Passive fill with real exchange fee $0.05 on $100 notional ($500/M > $5/M):
        // (1) Must dispatch hedge IMMEDIATELY on next tick (0 ms pre-send delay, avoiding 630ms+RTT);
        // (2) Cost breaker must NOT trip until 60s reconciled checkpoint evaluate_reconciled_cost_breaker().
        eng.on_passive_fill_with_actual_fee(10_000, OrderSide::Buy, None, 1.0, 100.0, Some(0.05))
            .unwrap();
        assert_eq!(eng.halt_reason(), None);

        let step = eng
            .on_book(
                10_001,
                book(99.98, 100.02, 5.0, 10_001),
                book(99.99, 100.01, 5.0, 10_001),
            )
            .unwrap();
        let d = step
            .hedge_dispatch
            .expect("live mode must dispatch immediately without double-sleeping 330ms");
        eng.on_hedge_complete(10_310, d.hedge_id, 1.0, 100.00, false)
            .unwrap();
        assert_eq!(eng.halt_reason(), None);

        // At 60s checkpoint with real reconciled exchange fills, cost breaker evaluates $/M and halts.
        let cost = eng
            .evaluate_reconciled_cost_breaker(70_000, 100.0, 0.05)
            .unwrap()
            .unwrap();
        assert!(cost > 5.0, "expected > $5/M, got {cost}");
        assert_eq!(eng.halt_reason(), Some(HaltReason::CostPerMillionBreached));
    }

    #[test]
    fn carry_rotation_enforces_1tick_spread_300ms_quiet_4h_to_24h_hold_and_side_alternation() {
        let mut cfg = test_cfg();
        cfg.tick_size = 0.01;
        cfg.clip_usd = 100.0;
        cfg.max_inventory_usd = 200.0;
        cfg.carry_rotation = CarryRotationConfig {
            enabled: true,
            min_hold_ms: 4 * 3_600_000,
            max_hold_ms: 24 * 3_600_000,
            max_spread_ticks: 1,
            quiet_book_ms: 300,
            min_net_carry_bps: 1.0,
            alternate_sides: true,
        };
        let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();
        // Long Arcus / Short RH receives (rh_rate - arc_rate) = +0.5 bp/hr -> +2.0 bps over 4h >= 1.0 bp.
        eng.on_funding_rates(1_000, -0.2, 0.3).unwrap();

        // 1) Wide spread (2 ticks = 0.02 > 1 tick) blocked even after 300ms quiet.
        let wide = eng
            .on_book(
                1_000,
                book(99.99, 100.01, 5.0, 1_000),
                book(99.99, 100.01, 5.0, 1_000),
            )
            .unwrap();
        assert_eq!(wide.quote_action_len, 0);

        // 2) 1-tick spread arrives at t=2_000 -> book changed, so quiet_book_ms=300 blocks at t=2_000 & t=2_200.
        let moved = eng
            .on_book(
                2_000,
                book(100.00, 100.01, 5.0, 2_000),
                book(100.00, 100.01, 5.0, 2_000),
            )
            .unwrap();
        assert_eq!(moved.quote_action_len, 0);
        let too_soon = eng
            .on_book(
                2_200,
                book(100.00, 100.01, 5.0, 2_200),
                book(100.00, 100.01, 5.0, 2_200),
            )
            .unwrap();
        assert_eq!(too_soon.quote_action_len, 0);

        // 3) At t=2_300 (>= 300ms quiet), 1-tick spread + favorable carry opens ONLY Buy (side alternation #1).
        let open_buy = eng
            .on_book(
                2_300,
                book(100.00, 100.01, 5.0, 2_300),
                book(100.00, 100.01, 5.0, 2_300),
            )
            .unwrap();
        assert_eq!(open_buy.quote_action_len, 1);
        let buy_seq = match open_buy.quote_actions[0].unwrap() {
            QuoteActionKind::PlacePostOnly {
                side: OrderSide::Buy,
                order_seq,
                ..
            } => order_seq,
            other => panic!("expected Buy open, got {other:?}"),
        };

        // Fill Buy @ 100.00 and hedge Sell @ 100.00.
        eng.on_passive_fill(2_350, OrderSide::Buy, Some(buy_seq), 1.0, 100.00)
            .unwrap();
        let h_buy = eng
            .on_book(
                2_700,
                book(100.00, 100.01, 5.0, 2_700),
                book(100.00, 100.01, 5.0, 2_700),
            )
            .unwrap()
            .hedge_dispatch
            .unwrap();
        eng.on_hedge_complete(2_710, h_buy.hedge_id, 1.0, 100.00, false)
            .unwrap();

        // 4) Inside 4h min_hold (e.g. +2h): zero opening or unwinding quotes!
        let mid_hold = eng
            .on_book(
                2_350 + 2 * 3_600_000,
                book(100.00, 100.01, 5.0, 2_350 + 2 * 3_600_000),
                book(100.00, 100.01, 5.0, 2_350 + 2 * 3_600_000),
            )
            .unwrap();
        assert_eq!(mid_hold.quote_action_len, 0);

        // 5) After 4h min_hold (+4h + 300ms quiet), Sell unwind activates and closes flat!
        let t_unwind = 2_350 + 4 * 3_600_000 + 500;
        let unwind = eng
            .on_book(
                t_unwind,
                book(100.00, 100.01, 5.0, t_unwind),
                book(100.00, 100.01, 5.0, t_unwind),
            )
            .unwrap();
        assert_eq!(unwind.quote_action_len, 1);
        let sell_unwind_seq = match unwind.quote_actions[0].unwrap() {
            QuoteActionKind::PlacePostOnly {
                side: OrderSide::Sell,
                order_seq,
                ..
            } => order_seq,
            other => panic!("expected Sell unwind, got {other:?}"),
        };
        eng.on_passive_fill(
            t_unwind + 50,
            OrderSide::Sell,
            Some(sell_unwind_seq),
            1.0,
            100.01,
        )
        .unwrap();
        let h_sell = eng
            .on_book(
                t_unwind + 400,
                book(100.00, 100.01, 5.0, t_unwind + 400),
                book(100.00, 100.01, 5.0, t_unwind + 400),
            )
            .unwrap()
            .hedge_dispatch
            .unwrap();
        eng.on_hedge_complete(t_unwind + 410, h_sell.hedge_id, 1.0, 100.01, false)
            .unwrap();

        // 6) Flip carry sign for short Arcus / Long RH (+0.5 bp/hr) -> next open alternates to Sell!
        let t_cycle2 = t_unwind + 1_000;
        eng.on_funding_rates(t_cycle2, 0.3, -0.2).unwrap();
        let open_sell = eng
            .on_book(
                t_cycle2 + 300,
                book(100.00, 100.01, 5.0, t_cycle2 + 300),
                book(100.00, 100.01, 5.0, t_cycle2 + 300),
            )
            .unwrap();
        assert_eq!(open_sell.quote_action_len, 1);
        assert!(matches!(
            open_sell.quote_actions[0],
            Some(QuoteActionKind::PlacePostOnly {
                side: OrderSide::Sell,
                ..
            })
        ));
    }

    #[test]
    fn cross_order_identity_conflict_refuses_release_and_flags_both_orders_for_reconciliation() {
        let mut oms = ArcusMakerOms::new();
        let cid_a = format_arcus_client_id(1, 1).unwrap();
        let cid_b = format_arcus_client_id(1, 2).unwrap();

        // Order A (seq 1) is confirmed open with ord-A; Order B (seq 2) is submitted/202 without ord-B yet.
        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 1,
            side: OrderSide::Buy,
            client_id: cid_a.clone(),
            intent_id: cid_a.clone(),
            price: 100.0,
            qty: 1.0,
            now_ms: 1_000,
        });
        oms.on_place_receipt(1, 200, Some("ord-A".to_owned()), "OPEN");
        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 2,
            side: OrderSide::Sell,
            client_id: cid_b.clone(),
            intent_id: cid_b.clone(),
            price: 100.1,
            qty: 2.0,
            now_ms: 1_010,
        });
        oms.on_place_receipt(2, 202, None, "ACK");

        // Codex P1 conflict fixture: event names order B's client_id AND order A's order_id.
        assert_eq!(
            oms.lookup_order_identity(Some(&cid_b), Some("ord-A")),
            OrderIdentityLookup::Conflict {
                by_client_id: 2,
                by_order_id: 1,
            }
        );
        assert_eq!(oms.find_seq(Some(&cid_b), Some("ord-A")), None);

        // Neither mark_open nor fill may mutate or release A or B; both are flagged for reconciliation.
        assert!(oms.mark_open(Some(&cid_b), Some("ord-A")).is_none());
        assert_eq!(oms.get(1).unwrap().state, MakerOrderState::Open);
        assert_eq!(
            oms.get(2).unwrap().state,
            MakerOrderState::GatewayAccepted202
        );
        assert_eq!(oms.get(2).unwrap().order_id, None);
        assert!(oms.needs_reconciliation(1));
        assert!(oms.needs_reconciliation(2));
        assert_eq!(oms.due_reconcile_seqs(1_050, true), vec![1, 2]);

        assert!(
            oms.on_trade_fill_observed("15:ord-A:t1", Some(&cid_b), Some("ord-A"), 1.0)
                .is_none()
        );
        assert!(
            oms.on_fill_observed(Some(&cid_b), Some("ord-A"), 1.0)
                .is_none()
        );
        assert_eq!(oms.reserved_qty(1), Some(Decimal::ONE));
        assert_eq!(oms.reserved_qty(2), Some(Decimal::TWO));
        assert!((oms.get(1).unwrap().remaining_qty - 1.0).abs() < 1e-12);
        assert!((oms.get(2).unwrap().remaining_qty - 2.0).abs() < 1e-12);
        assert_eq!(oms.len(), 2);

        // Regression: consistent-ID fill releases A normally; single-ID fill releases B normally.
        let rel_a = oms
            .on_trade_fill_observed("15:ord-A:t2", Some(&cid_a), Some("ord-A"), 1.0)
            .expect("consistent-ID fill must release order A");
        assert_eq!(rel_a.order_seq, 1);
        assert!(!oms.needs_reconciliation(1));

        // Even after A is removed from live tracking, UnifiedOms still remembers ord-A -> cid_a,
        // so naming B's client_id with A's retired order_id is still refused as RetiredConflict!
        assert_eq!(
            oms.lookup_order_identity(Some(&cid_b), Some("ord-A")),
            OrderIdentityLookup::RetiredConflict { by_client_id: 2 }
        );
        assert!(
            oms.on_trade_fill_observed("15:ord-A:t3", Some(&cid_b), Some("ord-A"), 2.0)
                .is_none()
        );
        assert_eq!(oms.reserved_qty(2), Some(Decimal::TWO));

        // Single-ID fill (client_id only) for B releases B cleanly.
        let rel_b = oms
            .on_trade_fill_observed("15:ord-B:t1", Some(&cid_b), None, 2.0)
            .expect("single-ID fill must release order B");
        assert_eq!(rel_b.order_seq, 2);
        assert!(oms.is_empty());
        assert_eq!(oms.total_reserved_qty(), Decimal::ZERO);
    }

    #[test]
    fn live_0ms_and_replay_330ms_hedge_dispatch_delays_are_separated() {
        let mut cfg = test_cfg();
        assert_eq!(cfg.live_hedge_dispatch_delay_ms, 0);
        assert_eq!(cfg.effective_replay_hedge_delay_ms(), 330);

        // Even if rh_speedbump_ms / submit_rtt_ms are 0 and replay_hedge_delay_ms is 330,
        // live mode dispatches immediately at 0 ms (including orphan retries).
        cfg.rh_speedbump_ms = 0;
        cfg.submit_rtt_ms = 0;
        cfg.replay_hedge_delay_ms = Some(330);
        assert!(cfg.validate().is_ok());

        let mut live_eng = ArcusRhTurnoverEngine::new_live(cfg.clone()).unwrap();
        assert_eq!(live_eng.effective_pre_send_hedge_delay_ms(), 0);
        live_eng
            .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
            .unwrap();
        let d_live = live_eng
            .on_book(
                1_000,
                book(99.98, 100.02, 5.0, 1_000),
                book(99.99, 100.01, 5.0, 1_000),
            )
            .unwrap()
            .hedge_dispatch
            .expect("live mode must dispatch at 0 ms");
        // Failed IOC retry also re-queues at 0 ms in live mode.
        live_eng
            .on_hedge_complete(1_010, d_live.hedge_id, 0.0, 0.0, true)
            .unwrap();
        assert!(
            live_eng
                .on_book(
                    1_010,
                    book(99.98, 100.02, 5.0, 1_010),
                    book(99.99, 100.01, 5.0, 1_010),
                )
                .unwrap()
                .hedge_dispatch
                .is_some(),
            "live orphan retry must not sleep 330 ms"
        );

        // Offline replay mode preserves exact 330 ms pre-send hedge delay.
        let mut replay_eng = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        assert_eq!(replay_eng.effective_pre_send_hedge_delay_ms(), 330);
        replay_eng
            .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
            .unwrap();
        assert!(
            replay_eng
                .on_book(
                    1_329,
                    book(99.98, 100.02, 5.0, 1_329),
                    book(99.99, 100.01, 5.0, 1_329),
                )
                .unwrap()
                .hedge_dispatch
                .is_none(),
            "replay must hold hedge before +330 ms"
        );
        assert!(
            replay_eng
                .on_book(
                    1_330,
                    book(99.98, 100.02, 5.0, 1_330),
                    book(99.99, 100.01, 5.0, 1_330),
                )
                .unwrap()
                .hedge_dispatch
                .is_some(),
            "replay must dispatch hedge at +330 ms"
        );

        // Replay 0 ms override is still rejected by config validation.
        cfg.replay_hedge_delay_ms = Some(0);
        assert!(cfg.validate().is_err());
    }
}
