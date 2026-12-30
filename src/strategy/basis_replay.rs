//! Venue-agnostic cross-venue basis continuous replay & ADL/Oracle stress evaluator (`S2 / S3`).
//!
//! Contains ZERO dependencies on `crate::exchanges::*`: drives [`BasisCoreEngine`] across
//! normalized two-leg [`BasisReplayFrame`] streams (including direct conversion from compiled
//! [`PerpFrame`] tapes) under `#694` continuous-coverage accounting, marketable-touch IOC
//! simulation, and deterministic ADL surviving-leg reduction checks.

#[path = "basis_replay_wp2.rs"]
pub mod wp2;

use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::execution::oms::{OmsSide, OmsTimeInForce};
use crate::execution::types::{VenueId, VenueMarketId};
use crate::order_budget::{
    BatchQuotaMode, LighterStandardBudget, OrderBudgetConfig, OrderIntentClass, VenueOrderBudget,
};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints, BasisMarketContext,
    FundingClockSample, NormalizedLegBook, ResidualRecoveryPolicy, quantize_shared_step_qty,
    quantize_step_qty, session_regime_at,
};
use crate::strategy::pipeline_driver::{
    DEFAULT_MAX_CONTINUOUS_EVAL_GAP_MS, FULL_10H_CONTINUOUS_MS, ReplayWindowSpec,
};
use crate::strategy::pipeline_tape::load_perp_frames_from_path;
use crate::strategy::relative_value::Frame as PerpFrame;
use crate::strategy::tail_risk::{AdlDeltaBreakerConfig, PairedLeg};
use crate::strategy::track02_allocator::{EdgePerQuotaConfig, Track02ExtensionsConfig};
use crate::strategy::{kalman_basis::SessionRegime, slow_band::SlowBandConfig};
use aleph_domain::{Clock, VirtualClock};
use aleph_exec::{OrderSubmitRequest, SimVenueGateway, VenueGateway};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::rc::Rc;

fn decimal_from_f64(value: f64) -> Option<Decimal> {
    if !value.is_finite() {
        return None;
    }
    Decimal::from_f64_retain(value)
}

/// Synthetic or replayed forced exchange Auto-Deleveraging position shrinkage on one leg.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AdlShockEvent {
    pub leg: PairedLeg,
    /// Fraction of open position forcibly closed (`(0, 1]`).
    pub cut_fraction: f64,
}

/// One chronological two-leg snapshot for [`run_continuous_basis_replay`].
#[derive(Debug, Clone, PartialEq)]
pub struct BasisReplayFrame {
    pub now_ms: u64,
    pub primary: NormalizedLegBook,
    pub hedge: NormalizedLegBook,
    pub reference_oracle_px: Option<Decimal>,
    pub regime: SessionRegime,
    pub primary_lease_ok: bool,
    pub adl_shock: Option<AdlShockEvent>,
    pub funding_clock: Option<FundingClockSample>,
    pub hedge_rtt_ms: Option<f64>,
    pub realized_vol_bps_per_sqrt_s: Option<f64>,
    pub leg_settlements: [Vec<funding::LegSettledFunding>; 2],
    pub fx_quote: Option<crate::strategy::pair_basis::FxQuote>,
}

fn default_tape_session_regime() -> SessionRegime {
    SessionRegime::OffHours
}

fn default_sequential_first_leg() -> PairedLeg {
    PairedLeg::Primary
}

fn default_true() -> bool {
    true
}

/// Execution sequencing mode for [`run_continuous_basis_replay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayExecutionMode {
    /// Legacy simultaneous dispatch of both primary and hedge legs.
    #[default]
    Simultaneous,
    /// Sequential bounded dispatch: send static `sequential_first_leg` first, wait for
    /// its confirmed fill quantity, and only then dispatch the second (fast) leg.
    SequentialBounded,
}

/// Asymmetric Lighter Standard rate-limit bucket parameters for one leg:
/// `40 L2Create/60s` + `40 L2Cancel/60s` + `60 REST/60s` (`PerTransaction`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LighterStandardLegBudgetConfig {
    pub window_ms: u64,
    pub max_creates_per_window: u32,
    pub max_cancels_per_window: u32,
    pub max_rest_per_window: u32,
    pub entry_soft_cap_pct: u8,
    pub cooldown_ms_on_rate_limit: u64,
    pub max_consecutive_rate_limits_before_halt: u32,
}

impl Default for LighterStandardLegBudgetConfig {
    fn default() -> Self {
        Self {
            window_ms: LighterStandardBudget::WINDOW_MS,
            max_creates_per_window: 40,
            max_cancels_per_window: 40,
            max_rest_per_window: LighterStandardBudget::HARD_CAP_PER_MIN,
            entry_soft_cap_pct: 100,
            cooldown_ms_on_rate_limit: LighterStandardBudget::MIN_COOLDOWN_MS,
            max_consecutive_rate_limits_before_halt: 3,
        }
    }
}

impl LighterStandardLegBudgetConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.window_ms > 0,
            "lighter_standard_leg_budget.window_ms must be > 0"
        );
        ensure!(
            self.max_creates_per_window > 0
                && self.max_cancels_per_window > 0
                && self.max_rest_per_window > 0,
            "lighter_standard_leg_budget max_*_per_window must all be > 0"
        );
        ensure!(
            (1..=100).contains(&self.entry_soft_cap_pct),
            "lighter_standard_leg_budget.entry_soft_cap_pct must be in 1..=100"
        );
        ensure!(
            self.cooldown_ms_on_rate_limit > 0,
            "lighter_standard_leg_budget.cooldown_ms_on_rate_limit must be > 0"
        );
        ensure!(
            self.max_consecutive_rate_limits_before_halt > 0,
            "lighter_standard_leg_budget.max_consecutive_rate_limits_before_halt must be > 0"
        );
        Ok(())
    }
}

/// Per-leg order rate-limit budget configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplayLegBudgetConfig {
    /// Single sliding-window budget (`VenueOrderBudget`).
    SlidingWindow(OrderBudgetConfig),
    /// Lighter Standard split buckets (`40 L2Create/60s` + `40 L2Cancel/60s` + `60 REST/60s`).
    LighterStandard(LighterStandardLegBudgetConfig),
}

impl ReplayLegBudgetConfig {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::SlidingWindow(cfg) => cfg.validate(),
            Self::LighterStandard(cfg) => cfg.validate(),
        }
    }
}

/// Bounded reduce-only unwind policy when only leg 1 fills (`single_leg_orphans`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrphanUnwindConfig {
    /// Enable bounded reduce-only orphan unwind state machine (default `false` for legacy compat).
    pub enabled: bool,
    /// Reaction delay before dispatching the reduce-only unwind (`ms`, e.g. `100` or `200`).
    pub unwind_delay_ms: u64,
    /// Protective slippage limit in bps from touch for the unwind order (e.g. `8.0`).
    pub protective_limit_bps: f64,
    /// Maximum unwind retries before stopping (`0` = unlimited within `max_hold_ms`).
    pub max_retries: u32,
    /// Minimum interval between unwind retries (`ms`, default `100`).
    pub retry_interval_ms: u64,
    /// Maximum hold duration for bounded orphan unwind attempts (`ms`, `0` = unlimited).
    pub max_hold_ms: u64,
}

impl Default for OrphanUnwindConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            unwind_delay_ms: 100,
            protective_limit_bps: 8.0,
            max_retries: 3,
            retry_interval_ms: 100,
            max_hold_ms: 1_000,
        }
    }
}

impl OrphanUnwindConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.protective_limit_bps.is_finite()
                && self.protective_limit_bps > 0.0
                && self.protective_limit_bps <= 500.0,
            "orphan_unwind.protective_limit_bps must be finite and in (0, 500]"
        );
        ensure!(
            self.retry_interval_ms > 0,
            "orphan_unwind.retry_interval_ms must be > 0"
        );
        if self.enabled && self.max_hold_ms > 0 {
            ensure!(
                self.max_hold_ms > self.unwind_delay_ms,
                "orphan_unwind.max_hold_ms must exceed unwind_delay_ms"
            );
        }
        Ok(())
    }
}

/// Synthetic exchange-originated HTTP 429 rate-limit burst event injected at `trigger_at_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SyntheticRateLimitBurst {
    /// Simulation timestamp of the refusal (ms). Zero uses the first observed frame.
    pub trigger_at_ms: u64,
    /// Target leg whose budget records the 429 (`Hedge` default = shared Lighter L1).
    pub leg: PairedLeg,
    /// Optional `Retry-After` cooldown override (`ms`); `None` enforces at least 60s (`LighterStandardBudget::MIN_COOLDOWN_MS`).
    pub retry_after_ms: Option<u64>,
}

impl Default for SyntheticRateLimitBurst {
    fn default() -> Self {
        Self {
            trigger_at_ms: 0,
            leg: PairedLeg::Hedge,
            retry_after_ms: None,
        }
    }
}

impl SyntheticRateLimitBurst {
    fn scheduled(bursts: &[Self]) -> VecDeque<Self> {
        let mut ordered = bursts.to_vec();
        ordered.sort_by_key(|burst| burst.trigger_at_ms);
        ordered.into()
    }

    fn next_due(queue: &mut VecDeque<Self>, now_ms: u64) -> Option<Self> {
        if queue.front()?.trigger_at_ms == 0 {
            // Once the first observation is known, anchor omitted times after any earlier refusals.
            for burst in queue.iter_mut().take_while(|b| b.trigger_at_ms == 0) {
                burst.trigger_at_ms = now_ms;
            }
            queue
                .make_contiguous()
                .sort_by_key(|burst| burst.trigger_at_ms);
        }
        queue.pop_front_if(|burst| burst.trigger_at_ms <= now_ms)
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(ms) = self.retry_after_ms {
            ensure!(
                ms > 0,
                "synthetic_rate_limit_bursts.retry_after_ms must be > 0"
            );
        }
        Ok(())
    }
}

/// Policy governing how cumulative book depletion reconciles across book updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookDepletionMode {
    /// Reset consumed depth whenever raw displayed size changes (legacy golden-parity default).
    #[default]
    LegacyExactMatch,
    /// Carry over residual consumed depth across displayed size changes:
    /// `consumed' = (prev_consumed - (prev_raw - raw_sz).max(0)).max(0).min(raw_sz)`.
    CausalDeltaPessimistic,
}

/// Venue execution latency, feed latency, cancel-in-flight, sequencing, book depletion,
/// and per-leg order-rate configuration for [`run_continuous_basis_replay`].
/// Defaults preserve legacy zero-delay/unlimited replay while enabling W38 book depletion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReplayExecutionLatencyConfig {
    /// Fixed strategy clock anchored at warm-up start. Requires a frame at each order arrival.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_interval_ms: Option<std::num::NonZeroU64>,
    /// Retain a reconciled, per-symbol entry-episode ledger in same-kernel reports.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub episode_ledger: bool,
    #[serde(default)]
    pub cycle_ledger: bool,
    /// Execution arrival delay on primary-leg IOC/taker orders (`ms`, default `0`).
    pub primary_order_delay_ms: u64,
    /// Execution arrival delay on hedge-leg IOC/taker orders (`ms`, default `0`).
    pub hedge_order_delay_ms: u64,
    /// Market-data feed arrival delay for the primary leg (`ms`, default `0`).
    pub primary_feed_delay_ms: u64,
    /// Market-data feed arrival delay for the hedge leg (`ms`, default `0`).
    pub hedge_feed_delay_ms: u64,
    /// Minimum cancel/re-quote cooldown and cancel-in-flight propagation delay (`ms`, default `0`).
    pub cancel_delay_ms: u64,
    /// Optional sliding-window order budget applied to both legs (exits/hedges remain exempt).
    pub order_budget: Option<OrderBudgetConfig>,
    /// Optional per-leg budget for the primary leg (overrides `order_budget` for primary).
    pub primary_order_budget: Option<ReplayLegBudgetConfig>,
    /// Optional per-leg budget for the hedge leg (overrides `order_budget` for hedge).
    pub hedge_order_budget: Option<ReplayLegBudgetConfig>,
    /// Execution sequencing mode (`Simultaneous` default vs `SequentialBounded`).
    pub execution_mode: ReplayExecutionMode,
    /// Static first leg dispatched in `SequentialBounded` mode (default `PairedLeg::Primary`;
    /// never dynamically switched).
    #[serde(default = "default_sequential_first_leg")]
    pub sequential_first_leg: PairedLeg,
    /// Enforce mandatory 4-leg roundtrip fee gate (`2 * (primary_taker_fee_bps +
    /// hedge_taker_fee_bps)` or `roundtrip_fee_bps` if set) on entries.
    pub enforce_roundtrip_fee_gate: bool,
    /// Optional explicit 4-leg roundtrip fee hurdle in bps (implies gate when `Some`).
    pub roundtrip_fee_bps: Option<f64>,
    /// Enable cumulative same-price-band book depletion tracking across ticks (W38, default `true`).
    #[serde(default = "default_true")]
    pub enable_book_depletion: bool,
    /// Depletion reconciliation policy across book updates (default `LegacyExactMatch`).
    #[serde(default)]
    pub book_depletion_mode: BookDepletionMode,
    /// Bounded reduce-only unwind policy when only leg 1 fills.
    pub orphan_unwind: OrphanUnwindConfig,
    /// Optional worst-case in-flight + unclosed residual notional reserve cap in USD (e.g. `500.0`).
    pub max_worst_case_residual_notional_usd: Option<f64>,
    /// Opt-in active reduce-only flattening during the terminal `in_drain` window (default `false`).
    #[serde(default)]
    pub drain_flatten_positions: bool,
    /// Optional deterministic SplitMix64 seed for additive order RTT delay jitter (`None` = disabled).
    #[serde(default)]
    pub jitter_seed: Option<u64>,
    /// Maximum uniform additive RTT order delay jitter in `ms` (`0` = disabled, bit-identical).
    #[serde(default)]
    pub order_delay_jitter_ms: u64,
    /// Optional opt-in synthetic exchange HTTP 429 burst events (default empty).
    #[serde(default)]
    pub synthetic_rate_limit_bursts: Vec<SyntheticRateLimitBurst>,
}

impl Default for ReplayExecutionLatencyConfig {
    fn default() -> Self {
        Self {
            decision_interval_ms: None,
            episode_ledger: false,
            cycle_ledger: false,
            primary_order_delay_ms: 0,
            hedge_order_delay_ms: 0,
            primary_feed_delay_ms: 0,
            hedge_feed_delay_ms: 0,
            cancel_delay_ms: 0,
            order_budget: None,
            primary_order_budget: None,
            hedge_order_budget: None,
            execution_mode: ReplayExecutionMode::Simultaneous,
            sequential_first_leg: default_sequential_first_leg(),
            enforce_roundtrip_fee_gate: false,
            roundtrip_fee_bps: None,
            enable_book_depletion: true,
            book_depletion_mode: BookDepletionMode::LegacyExactMatch,
            orphan_unwind: OrphanUnwindConfig::default(),
            max_worst_case_residual_notional_usd: None,
            drain_flatten_positions: false,
            jitter_seed: None,
            order_delay_jitter_ms: 0,
            synthetic_rate_limit_bursts: Vec::new(),
        }
    }
}

impl ReplayExecutionLatencyConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.episode_ledger || self.execution_mode == ReplayExecutionMode::SequentialBounded,
            "episode_ledger requires sequential_bounded replay"
        );
        ensure!(
            self.decision_interval_ms.is_none()
                || self.execution_mode == ReplayExecutionMode::SequentialBounded,
            "an independent decision clock requires sequential_bounded replay"
        );

        if let Some(budget) = &self.order_budget {
            budget.validate()?;
        }
        if let Some(budget) = &self.primary_order_budget {
            budget.validate()?;
        }
        if let Some(budget) = &self.hedge_order_budget {
            budget.validate()?;
        }
        if let Some(fee) = self.roundtrip_fee_bps {
            ensure!(
                fee.is_finite() && fee >= 0.0,
                "execution_latency.roundtrip_fee_bps must be finite and >= 0"
            );
        }
        self.orphan_unwind.validate()?;
        if let Some(cap) = self.max_worst_case_residual_notional_usd {
            ensure!(
                cap.is_finite() && cap > 0.0,
                "execution_latency.max_worst_case_residual_notional_usd must be finite and > 0"
            );
        }
        for burst in &self.synthetic_rate_limit_bursts {
            burst.validate()?;
        }
        Ok(())
    }
}

/// Configuration for [`run_continuous_basis_replay`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BasisReplayConfig {
    pub core: BasisCoreConfig,
    pub constraints: BasisLegConstraints,
    pub window: ReplayWindowSpec,
    pub initial_capital_usd: f64,
    pub daily_loss_limit_pct: f64,
    pub primary_taker_fee_bps: f64,
    pub hedge_taker_fee_bps: f64,
    /// Primary maker fee for resting ALO fills; `None` falls back to `primary_taker_fee_bps`.
    #[serde(default)]
    pub primary_maker_fee_bps: Option<f64>,
    #[serde(default = "default_tape_session_regime")]
    pub tape_session_regime: SessionRegime,
    /// When true, `run_basis_tape_file` derives per-frame `SessionRegime` from `frame.now_ms`
    /// via US-ET DST schedule instead of holding constant `tape_session_regime`.
    #[serde(default)]
    pub use_dynamic_session_regime: bool,
    #[serde(default)]
    pub execution_latency: ReplayExecutionLatencyConfig,
    #[serde(default)]
    pub track02_extensions: Option<Track02ExtensionsConfig>,
    #[serde(default)]
    pub slow_band: Option<SlowBandConfig>,
    #[serde(default)]
    pub cross_stablecoin_fx: Option<ReplayCrossStablecoinFxConfig>,
}

impl BasisReplayConfig {
    pub fn validate(&self) -> Result<()> {
        self.core.validate()?;
        self.constraints.validate()?;
        self.window.validate()?;
        self.execution_latency.validate()?;
        if let Some(fx) = &self.cross_stablecoin_fx {
            fx.validate()?;
        }
        ensure!(
            self.initial_capital_usd.is_finite() && self.initial_capital_usd > 0.0,
            "initial_capital_usd must be finite and > 0"
        );
        ensure!(
            self.daily_loss_limit_pct.is_finite()
                && self.daily_loss_limit_pct > 0.0
                && self.daily_loss_limit_pct < 1.0,
            "daily_loss_limit_pct must be finite and in (0, 1)"
        );
        ensure!(
            self.primary_taker_fee_bps.is_finite()
                && self.hedge_taker_fee_bps.is_finite()
                && self.primary_taker_fee_bps >= 0.0
                && self.hedge_taker_fee_bps >= 0.0,
            "taker fees must be finite and >= 0"
        );
        same_kernel_helpers::validate_passive_replay_config(self)
    }
}

/// Full report emitted by [`run_continuous_basis_replay`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasisReplayReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_interval_ms: Option<std::num::NonZeroU64>,
    pub eval_duration_ms: u64,
    pub observed_eval_span_ms: u64,
    pub max_eval_gap_ms: u64,
    pub is_full_10h_continuous: bool,
    pub warmup_ticks: u64,
    pub eval_ticks: u64,
    pub drain_ticks: u64,
    pub entries_filled: u64,
    pub exits_filled: u64,
    pub primary_adl_reduce_only_fills: u64,
    pub hedge_residual_fills: u64,
    pub non_reduce_only_residual_orders: u64,
    pub adl_halt_count: u64,
    pub oracle_blocked_ticks: u64,
    pub max_unplanned_residual_ms: u64,
    pub realized_pnl_usd: f64,
    pub fees_usd: f64,
    pub net_cash_usd: f64,
    pub peak_gross_notional_usd: f64,
    pub terminal_inv_primary: f64,
    pub terminal_inv_hedge: f64,
    pub daily_loss_risk_scale_end: f64,
    #[serde(default)]
    pub traded_notional_usd: f64,
    #[serde(default)]
    pub net_per_roundtrip_usd: Option<f64>,
    #[serde(default)]
    pub net_to_fee_ratio: Option<f64>,
    #[serde(default)]
    pub net_per_notional_bps: Option<f64>,
    #[serde(default)]
    pub rate_limit_blocked_entries: u64,
    #[serde(default)]
    pub latency_blocked_entries: u64,
    #[serde(default)]
    pub delayed_order_misses: u64,
    #[serde(default)]
    pub single_leg_orphans: u64,
    #[serde(default)]
    pub orphan_unwind_fills: u64,
    #[serde(default)]
    pub orphan_unwind_pnl_usd: f64,
    #[serde(default)]
    pub orphan_max_hold_ms: u64,
    #[serde(default)]
    pub cancel_in_flight_toxic_fills: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passive_leg1: Option<same_kernel_passive::PassiveLeg1Attribution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_ledger: Option<same_kernel_episodes::EpisodeLedger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_ledger: Option<same_kernel_cycles::CycleLedger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_drain_verified: Option<bool>,
    #[serde(default)]
    pub residual_reserve_blocked_entries: u64,
    #[serde(default)]
    pub drain_flatten_fills: u64,
    #[serde(default)]
    pub terminal_avg_cost_primary: f64,
    #[serde(default)]
    pub terminal_avg_cost_hedge: f64,
    #[serde(default)]
    pub terminal_mtm_unrealized_usd: f64,
    #[serde(default)]
    pub terminal_net_equity_delta_usd: f64,
    #[serde(default)]
    pub terminal_closable_l1: bool,
    #[serde(default)]
    pub toxicity_blocked_entries: u64,
    #[serde(default)]
    pub track02_depth_clipped_entries: u64,
    #[serde(default)]
    pub track02_hybrid_hedge_plans: u64,
    #[serde(default)]
    pub track02_carry_holds: u64,
    #[serde(default)]
    pub track02_carry_urgent_flattens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_attribution: Option<funding::FundingTimelineAttribution>,
    /// True only if all held intervals had a known funding clock and all exposed slots reconciled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_evidence_complete: Option<bool>,
    #[serde(default)]
    pub fx_blocked_entries: u64,
}

#[path = "basis_replay_frame_cursor.rs"]
mod frame_cursor;
#[path = "basis_replay_funding.rs"]
mod funding;
#[path = "basis_replay_fx.rs"]
mod replay_fx;
use frame_cursor::{
    PerpFrameConvertCfg, PerpFrameCursor, convert_perp_frames, perp_frame_to_basis_frame,
};
pub use funding::{FundingTimelineAttribution, LegSettledFunding};
use funding::{FundingTimelineTracker, LegTouchFill, ReplayCashLedger, fill_leg_at_touch};
pub use replay_fx::ReplayCrossStablecoinFxConfig;

fn reducible_qty(inv: Decimal, is_buy: bool) -> Decimal {
    if (is_buy && inv < Decimal::ZERO) || (!is_buy && inv > Decimal::ZERO) {
        inv.abs()
    } else {
        Decimal::ZERO
    }
}

fn replay_protective_limit(touch_px: Decimal, is_buy: bool, slippage_bps: f64) -> Option<Decimal> {
    let slip = decimal_from_f64(slippage_bps / 10_000.0)?;
    let mult = if is_buy {
        Decimal::ONE + slip
    } else {
        Decimal::ONE - slip
    };
    let px = touch_px * mult;
    (px > Decimal::ZERO).then_some(px)
}

fn effective_book_side_levels(book: &NormalizedLegBook, is_buy: bool) -> Vec<(Decimal, Decimal)> {
    let levels = if is_buy { &book.asks } else { &book.bids };
    if levels.is_empty() {
        let (px, sz) = if is_buy {
            (book.ask_px, book.ask_sz)
        } else {
            (book.bid_px, book.bid_sz)
        };
        if px > Decimal::ZERO && sz > Decimal::ZERO {
            vec![(px, sz)]
        } else {
            Vec::new()
        }
    } else {
        levels.clone()
    }
}

/// Per-leg, per-side cumulative same-price-band depth depletion tracker (W38).
///
/// Tracks displayed depth consumed at each price band across consecutive ticks as long as
/// `(price, raw_displayed_size)` remains unchanged on the feed. When a price band disappears
/// or its displayed size changes, its consumed depth resets to zero.
#[derive(Debug, Clone, Default)]
pub struct LegSideDepletion {
    /// price -> (last_observed_raw_size, cumulative_consumed_size)
    bands: BTreeMap<Decimal, (Decimal, Decimal)>,
    mode: BookDepletionMode,
}

impl LegSideDepletion {
    pub fn with_mode(mode: BookDepletionMode) -> Self {
        Self {
            bands: BTreeMap::new(),
            mode,
        }
    }

    fn reconciled_consumed(
        &self,
        prev_raw: Decimal,
        prev_consumed: Decimal,
        raw_sz: Decimal,
    ) -> Decimal {
        match self.mode {
            BookDepletionMode::LegacyExactMatch => {
                if prev_raw == raw_sz {
                    prev_consumed.min(raw_sz)
                } else {
                    Decimal::ZERO
                }
            }
            BookDepletionMode::CausalDeltaPessimistic => {
                let drop = (prev_raw - raw_sz).max(Decimal::ZERO);
                (prev_consumed - drop).max(Decimal::ZERO).min(raw_sz)
            }
        }
    }

    /// Synchronize against the latest raw levels from the feed (resetting refreshed or
    /// vanished price bands) and return remaining `(px, remaining_sz)` levels in book order.
    pub fn sync_and_remaining(
        &mut self,
        raw_levels: &[(Decimal, Decimal)],
    ) -> Vec<(Decimal, Decimal)> {
        let mut next_bands: BTreeMap<Decimal, (Decimal, Decimal)> = BTreeMap::new();
        let mut remaining = Vec::with_capacity(raw_levels.len());
        for &(px, raw_sz) in raw_levels {
            if px <= Decimal::ZERO || raw_sz <= Decimal::ZERO {
                continue;
            }
            let consumed = match self.bands.get(&px) {
                Some(&(prev_raw, prev_consumed)) => {
                    self.reconciled_consumed(prev_raw, prev_consumed, raw_sz)
                }
                None => Decimal::ZERO,
            };
            next_bands.insert(px, (raw_sz, consumed));
            let rem = (raw_sz - consumed).max(Decimal::ZERO);
            if rem > Decimal::ZERO {
                remaining.push((px, rem));
            }
        }
        self.bands = next_bands;
        remaining
    }

    /// Record consumed fill quantity across `raw_levels` in book priority order.
    pub fn record_fill(&mut self, raw_levels: &[(Decimal, Decimal)], filled_qty: Decimal) {
        if filled_qty <= Decimal::ZERO {
            return;
        }
        let mut left = filled_qty;
        let mode = self.mode;
        for &(px, raw_sz) in raw_levels {
            if left <= Decimal::ZERO {
                break;
            }
            if px <= Decimal::ZERO || raw_sz <= Decimal::ZERO {
                continue;
            }
            let entry = self.bands.entry(px).or_insert((raw_sz, Decimal::ZERO));
            if entry.0 != raw_sz {
                let carried = match mode {
                    BookDepletionMode::LegacyExactMatch => Decimal::ZERO,
                    BookDepletionMode::CausalDeltaPessimistic => {
                        let drop = (entry.0 - raw_sz).max(Decimal::ZERO);
                        (entry.1 - drop).max(Decimal::ZERO).min(raw_sz)
                    }
                };
                *entry = (raw_sz, carried);
            }
            let avail = (raw_sz - entry.1).max(Decimal::ZERO);
            if avail <= Decimal::ZERO {
                continue;
            }
            let take = left.min(avail);
            entry.1 = (entry.1 + take).min(raw_sz);
            left -= take;
        }
    }
}

/// Price-size ladder slice for one side of a leg book.
pub type BookLevels = Vec<(Decimal, Decimal)>;

/// Bid and ask cumulative depletion state for one venue leg.
#[derive(Debug, Clone, Default)]
pub struct LegBookDepletion {
    pub bids: LegSideDepletion,
    pub asks: LegSideDepletion,
}

impl LegBookDepletion {
    pub fn with_mode(mode: BookDepletionMode) -> Self {
        Self {
            bids: LegSideDepletion::with_mode(mode),
            asks: LegSideDepletion::with_mode(mode),
        }
    }

    /// Synchronize both sides against `book`, returning the remaining `(bids, asks)` slices.
    pub fn sync_book(&mut self, book: &NormalizedLegBook) -> (BookLevels, BookLevels) {
        let raw_bids = effective_book_side_levels(book, false);
        let raw_asks = effective_book_side_levels(book, true);
        (
            self.bids.sync_and_remaining(&raw_bids),
            self.asks.sync_and_remaining(&raw_asks),
        )
    }

    /// Materialize a depleted [`NormalizedLegBook`] view. When `for_engine` is `true`, a fully
    /// depleted side keeps a `1e-18` sentinel size so `BasisCoreConfig::book_problem` never
    /// rejects healthy opposite-side exits/ADL trims while `quantize_shared_step_qty` floors to 0.
    pub fn materialized_book(
        &mut self,
        book: &NormalizedLegBook,
        for_engine: bool,
    ) -> NormalizedLegBook {
        let (rem_bids, rem_asks) = self.sync_book(book);
        let empty_sz = if for_engine {
            Decimal::new(1, 18)
        } else {
            Decimal::ZERO
        };
        let (bid_px, bid_sz, bids) = if let Some(&(px, sz)) = rem_bids.first() {
            (px, sz, rem_bids)
        } else {
            (book.bid_px, empty_sz, vec![(book.bid_px, empty_sz)])
        };
        let (ask_px, ask_sz, asks) = if let Some(&(px, sz)) = rem_asks.first() {
            (px, sz, rem_asks)
        } else {
            (book.ask_px, empty_sz, vec![(book.ask_px, empty_sz)])
        };
        NormalizedLegBook {
            source_ms: book.source_ms,
            receipt_ms: book.receipt_ms,
            bid_px,
            bid_sz,
            ask_px,
            ask_sz,
            bids,
            asks,
        }
    }

    pub fn record_fill(&mut self, book: &NormalizedLegBook, is_buy: bool, filled_qty: Decimal) {
        let raw_levels = effective_book_side_levels(book, is_buy);
        if is_buy {
            self.asks.record_fill(&raw_levels, filled_qty);
        } else {
            self.bids.record_fill(&raw_levels, filled_qty);
        }
    }
}

/// Two-leg cumulative same-price-band depletion state for replay execution.
#[derive(Debug, Clone, Default)]
pub struct BookDepletionState {
    pub primary: LegBookDepletion,
    pub hedge: LegBookDepletion,
}

impl BookDepletionState {
    pub fn with_mode(mode: BookDepletionMode) -> Self {
        Self {
            primary: LegBookDepletion::with_mode(mode),
            hedge: LegBookDepletion::with_mode(mode),
        }
    }

    pub fn sync_frame(&mut self, primary: &NormalizedLegBook, hedge: &NormalizedLegBook) {
        let _ = self.primary.sync_book(primary);
        let _ = self.hedge.sync_book(hedge);
    }

    pub fn leg_mut(&mut self, leg: PairedLeg) -> &mut LegBookDepletion {
        match leg {
            PairedLeg::Primary => &mut self.primary,
            PairedLeg::Hedge => &mut self.hedge,
        }
    }

    pub fn materialized_book(
        &mut self,
        leg: PairedLeg,
        book: &NormalizedLegBook,
        for_engine: bool,
    ) -> NormalizedLegBook {
        self.leg_mut(leg).materialized_book(book, for_engine)
    }

    pub fn record_fill(
        &mut self,
        leg: PairedLeg,
        book: &NormalizedLegBook,
        is_buy: bool,
        filled_qty: Decimal,
    ) {
        self.leg_mut(leg).record_fill(book, is_buy, filled_qty);
    }
}

enum RestBudgetPool {
    SlidingWindow(VenueOrderBudget),
    LighterStandard(Box<LighterStandardBudget>),
}

impl RestBudgetPool {
    fn admit(&mut self, now_ms: u64, class: OrderIntentClass, weight: u32) -> bool {
        match self {
            Self::SlidingWindow(b) => b.admit(now_ms, class, weight).is_allowed(),
            Self::LighterStandard(b) => b.admit(now_ms, class, weight).is_allowed(),
        }
    }

    fn peek_admit(&self, now_ms: u64, class: OrderIntentClass, weight: u32) -> bool {
        match self {
            Self::SlidingWindow(b) => b.peek_admit(now_ms, class, weight).is_allowed(),
            Self::LighterStandard(b) => b.peek_admit(now_ms, class, weight).is_allowed(),
        }
    }

    fn record_dispatch(&mut self, now_ms: u64, weight: u32) {
        match self {
            Self::SlidingWindow(b) => b.record_dispatch(now_ms, weight),
            Self::LighterStandard(b) => b.record_dispatch(now_ms, weight),
        }
    }

    fn record_rate_limit(&mut self, now_ms: u64, retry_after_ms: Option<u64>) -> bool {
        match self {
            Self::SlidingWindow(b) => b.record_rate_limit(now_ms),
            Self::LighterStandard(b) => b.record_rate_limit(now_ms, retry_after_ms),
        }
    }

    fn utilization_pct(&mut self, now_ms: u64) -> f64 {
        match self {
            Self::SlidingWindow(b) => b.utilization_pct(now_ms),
            Self::LighterStandard(b) => {
                (f64::from(b.used_weight(now_ms))
                    / f64::from(LighterStandardBudget::HARD_CAP_PER_MIN))
                    * 100.0
            }
        }
    }
}

struct ReplayLegBudget {
    create_budget: VenueOrderBudget,
    cancel_budget: Option<VenueOrderBudget>,
    rest_budget: Option<RestBudgetPool>,
    synthetic_cooldown_until_ms: u64,
}

impl ReplayLegBudget {
    fn from_config(cfg: ReplayLegBudgetConfig) -> Result<Self> {
        match cfg {
            ReplayLegBudgetConfig::SlidingWindow(c) => Ok(Self {
                create_budget: VenueOrderBudget::new(c)?,
                cancel_budget: None,
                rest_budget: None,
                synthetic_cooldown_until_ms: 0,
            }),
            ReplayLegBudgetConfig::LighterStandard(c) => {
                c.validate()?;
                let create_cfg = OrderBudgetConfig {
                    window_ms: c.window_ms,
                    max_weight_per_window: c.max_creates_per_window,
                    entry_soft_cap_pct: c.entry_soft_cap_pct,
                    cooldown_ms_on_rate_limit: c.cooldown_ms_on_rate_limit,
                    max_consecutive_rate_limits_before_halt: c
                        .max_consecutive_rate_limits_before_halt,
                };
                let cancel_cfg = OrderBudgetConfig {
                    window_ms: c.window_ms,
                    max_weight_per_window: c.max_cancels_per_window,
                    entry_soft_cap_pct: c.entry_soft_cap_pct,
                    cooldown_ms_on_rate_limit: c.cooldown_ms_on_rate_limit,
                    max_consecutive_rate_limits_before_halt: c
                        .max_consecutive_rate_limits_before_halt,
                };
                let rest_pool = if c.window_ms == LighterStandardBudget::WINDOW_MS
                    && c.max_rest_per_window == LighterStandardBudget::HARD_CAP_PER_MIN
                    && c.cooldown_ms_on_rate_limit >= LighterStandardBudget::MIN_COOLDOWN_MS
                {
                    let soft = ((u64::from(c.max_rest_per_window)
                        * u64::from(c.entry_soft_cap_pct))
                        / 100)
                        .max(1)
                        .min(u64::from(LighterStandardBudget::HARD_CAP_PER_MIN))
                        as u32;
                    RestBudgetPool::LighterStandard(Box::new(LighterStandardBudget::new(
                        soft,
                        c.cooldown_ms_on_rate_limit,
                        c.max_consecutive_rate_limits_before_halt,
                    )?))
                } else {
                    let rest_cfg = OrderBudgetConfig {
                        window_ms: c.window_ms,
                        max_weight_per_window: c.max_rest_per_window,
                        entry_soft_cap_pct: c.entry_soft_cap_pct,
                        cooldown_ms_on_rate_limit: c.cooldown_ms_on_rate_limit,
                        max_consecutive_rate_limits_before_halt: c
                            .max_consecutive_rate_limits_before_halt,
                    };
                    RestBudgetPool::SlidingWindow(VenueOrderBudget::with_batch_mode(
                        rest_cfg,
                        BatchQuotaMode::PerTransaction,
                    )?)
                };
                Ok(Self {
                    create_budget: VenueOrderBudget::with_batch_mode(
                        create_cfg,
                        BatchQuotaMode::PerTransaction,
                    )?,
                    cancel_budget: Some(VenueOrderBudget::with_batch_mode(
                        cancel_cfg,
                        BatchQuotaMode::PerTransaction,
                    )?),
                    rest_budget: Some(rest_pool),
                    synthetic_cooldown_until_ms: 0,
                })
            }
        }
    }

    fn admit_create(&mut self, now_ms: u64, class: OrderIntentClass) -> bool {
        if !class.is_exempt() && now_ms < self.synthetic_cooldown_until_ms {
            return false;
        }
        let create_ok = self.create_budget.admit(now_ms, class, 1).is_allowed();
        let rest_ok = self
            .rest_budget
            .as_mut()
            .is_none_or(|r| r.admit(now_ms, class, 1));
        create_ok && rest_ok
    }

    fn peek_admit_create(&self, now_ms: u64, class: OrderIntentClass) -> bool {
        if !class.is_exempt() && now_ms < self.synthetic_cooldown_until_ms {
            return false;
        }
        let create_ok = self.create_budget.peek_admit(now_ms, class, 1).is_allowed();
        let rest_ok = self
            .rest_budget
            .as_ref()
            .is_none_or(|r| r.peek_admit(now_ms, class, 1));
        create_ok && rest_ok
    }

    fn record_create(&mut self, now_ms: u64) {
        self.create_budget.record_dispatch(now_ms, 1);
        if let Some(rest) = self.rest_budget.as_mut() {
            rest.record_dispatch(now_ms, 1);
        }
    }

    fn record_cancel(&mut self, now_ms: u64) {
        if let Some(cancel) = self.cancel_budget.as_mut() {
            cancel.record_dispatch(now_ms, 1);
            if let Some(rest) = self.rest_budget.as_mut() {
                rest.record_dispatch(now_ms, 1);
            }
        } else {
            self.create_budget.record_dispatch(now_ms, 1);
        }
    }

    fn record_rate_limit(&mut self, now_ms: u64) -> bool {
        self.synthetic_cooldown_until_ms = self
            .synthetic_cooldown_until_ms
            .max(now_ms.saturating_add(LighterStandardBudget::MIN_COOLDOWN_MS));
        let mut halted = self.create_budget.record_rate_limit(now_ms);
        if let Some(cancel) = self.cancel_budget.as_mut() {
            halted |= cancel.record_rate_limit(now_ms);
        }
        if let Some(rest) = self.rest_budget.as_mut() {
            halted |= rest.record_rate_limit(now_ms, None);
        }
        halted
    }

    fn record_rate_limit_with_retry(&mut self, now_ms: u64, retry_after_ms: Option<u64>) -> bool {
        let Some(ra) = retry_after_ms else {
            return self.record_rate_limit(now_ms);
        };
        self.synthetic_cooldown_until_ms = self
            .synthetic_cooldown_until_ms
            .max(now_ms.saturating_add(ra));
        let mut halted = self.create_budget.record_rate_limit(now_ms);
        if let Some(cancel) = self.cancel_budget.as_mut() {
            halted |= cancel.record_rate_limit(now_ms);
        }
        if let Some(rest) = self.rest_budget.as_mut() {
            halted |= rest.record_rate_limit(now_ms, Some(ra));
        }
        halted
    }

    fn utilization_pct(&mut self, now_ms: u64) -> f64 {
        let create_pct = self.create_budget.utilization_pct(now_ms);
        let rest_pct = self
            .rest_budget
            .as_mut()
            .map_or(0.0, |r| r.utilization_pct(now_ms));
        create_pct.max(rest_pct)
    }
}

struct FeedDelayBuffer {
    delay_ms: u64,
    queue: VecDeque<(u64, NormalizedLegBook)>,
    latest: Option<NormalizedLegBook>,
}

impl FeedDelayBuffer {
    fn new(delay_ms: u64) -> Self {
        Self {
            delay_ms,
            queue: VecDeque::new(),
            latest: None,
        }
    }

    fn push_and_advance(
        &mut self,
        now_ms: u64,
        book: &NormalizedLegBook,
    ) -> Option<NormalizedLegBook> {
        if self.delay_ms == 0 {
            self.latest = Some(book.clone());
            return self.latest.clone();
        }
        self.queue
            .push_back((now_ms.saturating_add(self.delay_ms), book.clone()));
        self.advance_to(now_ms)
    }

    fn advance_to(&mut self, now_ms: u64) -> Option<NormalizedLegBook> {
        while let Some((avail_ms, _)) = self.queue.front() {
            if *avail_ms <= now_ms {
                let (_, b) = self.queue.pop_front().expect("checked front");
                self.latest = Some(b);
            } else {
                break;
            }
        }
        self.latest.clone()
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingLegExecution {
    leg: PairedLeg,
    exec_at_ms: u64,
    is_buy: bool,
    qty: Decimal,
    limit_price: Decimal,
    reduce_only: bool,
    is_entry: bool,
    is_exit: bool,
    is_primary_adl_ro: bool,
    is_hedge_residual: bool,
    is_orphan_unwind: bool,
    is_sequential_leg2: bool,
    is_drain_flatten: bool,
}

#[derive(Debug, Clone, Copy)]
struct PendingCancel {
    leg: PairedLeg,
    sent_ms: u64,
    ack_ms: u64,
    active_from_ms: u64,
    is_buy: bool,
    qty: Decimal,
    limit_price: Decimal,
    reduce_only: bool,
    was_entry: bool,
    was_orphan_unwind: bool,
}

#[derive(Debug, Clone, Copy)]
struct SequentialLeg2Template {
    leg: PairedLeg,
    is_buy: bool,
    limit_price: Decimal,
    reduce_only: bool,
    is_entry: bool,
    is_exit: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct ActiveEntryCycle {
    active: bool,
    primary_filled: Decimal,
    hedge_filled: Decimal,
    primary_open_fee_usd: f64,
    hedge_open_fee_usd: f64,
    counted: bool,
    awaiting_hedge_recovery: bool,
    orphan_flagged: bool,
}

impl ActiveEntryCycle {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn record_leg_fill(&mut self, leg: PairedLeg, qty: Decimal, fee_usd: f64) {
        if qty <= Decimal::ZERO {
            return;
        }
        match leg {
            PairedLeg::Primary => {
                self.primary_filled += qty;
                self.primary_open_fee_usd += fee_usd;
            }
            PairedLeg::Hedge => {
                self.hedge_filled += qty;
                self.hedge_open_fee_usd += fee_usd;
            }
        }
    }

    fn both_filled(&self, dust: Decimal) -> bool {
        self.primary_filled > dust && self.hedge_filled > dust
    }

    fn any_filled(&self, dust: Decimal) -> bool {
        self.primary_filled > dust || self.hedge_filled > dust
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ActiveExitCycle {
    active: bool,
    primary_closed: Decimal,
    hedge_closed: Decimal,
    counted: bool,
}

impl ActiveExitCycle {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn record_leg_close(&mut self, leg: PairedLeg, qty: Decimal) {
        if qty <= Decimal::ZERO {
            return;
        }
        match leg {
            PairedLeg::Primary => self.primary_closed += qty,
            PairedLeg::Hedge => self.hedge_closed += qty,
        }
    }

    fn both_closed(&self, dust: Decimal) -> bool {
        self.primary_closed > dust && self.hedge_closed > dust
    }
}

#[derive(Debug, Clone, Copy)]
struct ActiveOrphanUnwind {
    leg: PairedLeg,
    detected_ms: u64,
    next_attempt_ms: u64,
    retries_used: u32,
    remaining_open_qty: Decimal,
    remaining_open_fee_usd: f64,
}

impl ActiveOrphanUnwind {
    fn take_open_fee_usd(&mut self, closed_qty: Decimal) -> f64 {
        if closed_qty <= Decimal::ZERO
            || self.remaining_open_qty <= Decimal::ZERO
            || self.remaining_open_fee_usd <= 0.0
        {
            return 0.0;
        }
        let ratio = (closed_qty / self.remaining_open_qty)
            .to_f64()
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        let fee_share = self.remaining_open_fee_usd * ratio;
        self.remaining_open_qty = (self.remaining_open_qty - closed_qty).max(Decimal::ZERO);
        self.remaining_open_fee_usd = (self.remaining_open_fee_usd - fee_share).max(0.0);
        fee_share
    }
}

#[derive(Clone, Copy)]
struct BookExecParams {
    step_size: Decimal,
    fee_bps: f64,
    is_buy: bool,
    qty: Decimal,
    limit_price: Decimal,
    reduce_only: bool,
    settle_scale: Decimal,
}

fn execute_single_leg_at_book(
    leg: PairedLeg,
    book: &NormalizedLegBook,
    p: BookExecParams,
    leg_pos: &mut Decimal,
    leg_cost_basis: &mut Decimal,
    ledger: &mut ReplayCashLedger,
) -> Result<(Decimal, Decimal)> {
    let BookExecParams {
        step_size,
        fee_bps,
        is_buy,
        qty,
        limit_price,
        reduce_only,
        settle_scale,
    } = p;
    let exec_px = if is_buy { book.ask_px } else { book.bid_px };
    let marketable = if is_buy {
        limit_price >= exec_px
    } else {
        limit_price <= exec_px
    };
    let vis = book.visible_size_within_limit(is_buy, limit_price);
    let exec_qty = if marketable {
        let cap = if reduce_only {
            qty.min(vis).min(reducible_qty(*leg_pos, is_buy))
        } else {
            qty.min(vis)
        };
        quantize_step_qty(cap, step_size).unwrap_or(Decimal::ZERO)
    } else {
        Decimal::ZERO
    };
    if exec_qty > Decimal::ZERO
        && let Some(exec_vwap) = book.vwap_within_limit(is_buy, limit_price, exec_qty)
    {
        let settled_vwap = exec_vwap
            .checked_mul(settle_scale)
            .context("settlement FX overflow")?;
        fill_leg_at_touch(
            leg_pos,
            leg_cost_basis,
            ledger,
            LegTouchFill {
                leg,
                is_buy,
                qty: exec_qty,
                exec_px: settled_vwap,
                fee_bps,
                count_traded_notional: true,
            },
        )?;
        return Ok((exec_qty, settled_vwap));
    }
    Ok((Decimal::ZERO, Decimal::ZERO))
}

fn execute_leg_with_depletion_vwap(
    leg: PairedLeg,
    raw_book: &NormalizedLegBook,
    depletion: Option<&mut BookDepletionState>,
    p: BookExecParams,
    leg_pos: &mut Decimal,
    leg_cost_basis: &mut Decimal,
    ledger: &mut ReplayCashLedger,
) -> Result<(Decimal, Decimal, f64, f64)> {
    let prev_fees = ledger.fees_usd;
    let prev_realized = ledger.realized_pnl_usd;
    let (filled, vwap) = if let Some(dep) = depletion {
        let eff_book = dep.materialized_book(leg, raw_book, false);
        let res = execute_single_leg_at_book(leg, &eff_book, p, leg_pos, leg_cost_basis, ledger)?;
        if res.0 > Decimal::ZERO {
            dep.record_fill(leg, raw_book, p.is_buy, res.0);
        }
        res
    } else {
        execute_single_leg_at_book(leg, raw_book, p, leg_pos, leg_cost_basis, ledger)?
    };
    Ok((
        filled,
        vwap,
        ledger.fees_usd - prev_fees,
        ledger.realized_pnl_usd - prev_realized,
    ))
}

fn execute_leg_with_depletion(
    leg: PairedLeg,
    raw_book: &NormalizedLegBook,
    depletion: Option<&mut BookDepletionState>,
    p: BookExecParams,
    leg_pos: &mut Decimal,
    leg_cost_basis: &mut Decimal,
    ledger: &mut ReplayCashLedger,
) -> Result<(Decimal, f64, f64)> {
    let (filled, _, fee_usd, realized_usd) = execute_leg_with_depletion_vwap(
        leg,
        raw_book,
        depletion,
        p,
        leg_pos,
        leg_cost_basis,
        ledger,
    )?;
    Ok((filled, fee_usd, realized_usd))
}

fn admit_replay_leg_budget(
    budget: Option<&SharedBudgetHandle>,
    now_ms: u64,
    class: OrderIntentClass,
) -> bool {
    budget.is_none_or(|b| b.borrow_mut().admit_create(now_ms, class))
}

fn admit_replay_entry_budget(
    primary_budget: Option<&SharedBudgetHandle>,
    hedge_budget: Option<&SharedBudgetHandle>,
    now_ms: u64,
) -> bool {
    admit_replay_leg_budget(
        primary_budget,
        now_ms,
        OrderIntentClass::RiskIncreasingEntry,
    ) && admit_replay_leg_budget(hedge_budget, now_ms, OrderIntentClass::RiskIncreasingEntry)
}

fn peek_replay_entry_budget(
    primary_budget: Option<&SharedBudgetHandle>,
    hedge_budget: Option<&SharedBudgetHandle>,
    now_ms: u64,
) -> bool {
    let peek = |budget: Option<&SharedBudgetHandle>| {
        budget.is_none_or(|b| {
            b.borrow()
                .peek_admit_create(now_ms, OrderIntentClass::RiskIncreasingEntry)
        })
    };
    peek(primary_budget) && peek(hedge_budget)
}

fn record_replay_rate_limit(
    budget: Option<&SharedBudgetHandle>,
    deadlines: &mut [u64; 2],
    burst: SyntheticRateLimitBurst,
) {
    if let Some(pool) = budget {
        pool.borrow_mut()
            .record_rate_limit_with_retry(burst.trigger_at_ms, burst.retry_after_ms);
    } else {
        let until = &mut deadlines[usize::from(burst.leg == PairedLeg::Hedge)];
        let cooldown = burst
            .retry_after_ms
            .unwrap_or(LighterStandardBudget::MIN_COOLDOWN_MS);
        *until = (*until).max(burst.trigger_at_ms.saturating_add(cooldown));
    }
}

fn record_replay_leg_dispatch(budget: Option<&SharedBudgetHandle>, now_ms: u64) {
    if let Some(b) = budget {
        b.borrow_mut().record_create(now_ms);
    }
}

fn record_replay_leg_cancel(budget: Option<&SharedBudgetHandle>, now_ms: u64) {
    if let Some(b) = budget {
        b.borrow_mut().record_cancel(now_ms);
    }
}

type SharedBudgetHandle = Rc<RefCell<ReplayLegBudget>>;

fn leg_budget_ref<'a>(
    leg: PairedLeg,
    primary: &'a Option<SharedBudgetHandle>,
    hedge: &'a Option<SharedBudgetHandle>,
) -> Option<&'a SharedBudgetHandle> {
    match leg {
        PairedLeg::Primary => primary.as_ref(),
        PairedLeg::Hedge => hedge.as_ref(),
    }
}

fn pending_cancel_notional_usd(
    pending_cancels: &[PendingCancel],
    pending_legs: &[PendingLegExecution],
    pm: f64,
    hm: f64,
    primary_scale: f64,
) -> f64 {
    let mut total = 0.0_f64;
    for pc in pending_cancels {
        let q = pc.qty.to_f64().unwrap_or(0.0);
        let px = pc.limit_price.to_f64().map_or(
            if pc.leg == PairedLeg::Primary { pm } else { hm },
            |raw| {
                if pc.leg == PairedLeg::Primary {
                    raw * primary_scale
                } else {
                    raw
                }
            },
        );
        total += q * px;
    }
    for pend in pending_legs {
        if pend.is_entry {
            let q = pend.qty.to_f64().unwrap_or(0.0);
            let px = pend.limit_price.to_f64().map_or(
                if pend.leg == PairedLeg::Primary {
                    pm
                } else {
                    hm
                },
                |raw| {
                    if pend.leg == PairedLeg::Primary {
                        raw * primary_scale
                    } else {
                        raw
                    }
                },
            );
            total += q * px;
        }
    }
    total
}

#[inline]
fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[derive(Clone, Copy)]
struct PortfolioEntryCandidate<'a> {
    candidate_usd: f64,
    conservative_usd: f64,
    min_executable_usd: Option<f64>,
    raw_edge_bp: f64,
    req_edge_bp: f64,
    vwap_net_edge_bp: Option<f64>,
    regime: SessionRegime,
    direction_primary_buy: bool,
    qty: Decimal,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    extra_px_floor: Option<Decimal>,
    passive_primary_limit_px: Option<Decimal>,
    primary_book: &'a NormalizedLegBook,
    hedge_book: &'a NormalizedLegBook,
    active_reserved_by_leg: (f64, f64),
    active_equity_delta_by_leg: (f64, f64),
}

#[derive(Clone, Copy)]
struct ExitActionInput<'b> {
    direction_primary_buy: bool,
    qty: Decimal,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    timed_out: bool,
    vis_p_rx_ms: u64,
    vis_h_rx_ms: u64,
    funding_clock: Option<FundingClockSample>,
    vis_p: &'b NormalizedLegBook,
    vis_h: &'b NormalizedLegBook,
}

#[derive(Clone, Copy)]
struct EntryActionInput<'b> {
    in_warmup: bool,
    in_drain: bool,
    pm: f64,
    hm: f64,
    direction_primary_buy: bool,
    qty: Decimal,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    raw_edge_bp: f64,
    req_edge_bp: f64,
    vis_p_rx_ms: u64,
    vis_h_rx_ms: u64,
    vis_p: &'b NormalizedLegBook,
    vis_h: &'b NormalizedLegBook,
}

struct ReplayRunner<'a> {
    cfg: &'a BasisReplayConfig,
    engine: BasisCoreEngine,
    daily_loss: DailyLossGuard,
    primary_budget: Option<SharedBudgetHandle>,
    hedge_budget: Option<SharedBudgetHandle>,
    depletion: Option<BookDepletionState>,
    primary_feed: FeedDelayBuffer,
    hedge_feed: FeedDelayBuffer,
    pending_legs: Vec<PendingLegExecution>,
    pending_cancels: Vec<PendingCancel>,
    seq_pending_leg2: Option<SequentialLeg2Template>,
    entry_cycle: ActiveEntryCycle,
    exit_cycle: ActiveExitCycle,
    orphan_unwind: Option<ActiveOrphanUnwind>,
    last_cancel_or_order_ms: Option<u64>,
    needs_reconcile: bool,
    dust: Decimal,
    inv_primary: Decimal,
    inv_hedge: Decimal,
    primary_cost: Decimal,
    hedge_cost: Decimal,
    ledger: ReplayCashLedger,
    jitter_state: Option<u64>,
    order_delay_jitter_ms: u64,
    synthetic_rate_limit_until_ms: [u64; 2],
    entries_filled: u64,
    exits_filled: u64,
    primary_adl_reduce_only_fills: u64,
    hedge_residual_fills: u64,
    non_reduce_only_residual_orders: u64,
    adl_halt_count: u64,
    oracle_blocked_ticks: u64,
    rate_limit_blocked_entries: u64,
    portfolio_notional_blocked_entries: u64,
    portfolio_downsized_entries: u64,
    latency_blocked_entries: u64,
    delayed_order_misses: u64,
    single_leg_orphans: u64,
    orphan_unwind_fills: u64,
    orphan_unwind_pnl_usd: f64,
    orphan_max_hold_ms: u64,
    cancel_in_flight_toxic_fills: u64,
    residual_reserve_blocked_entries: u64,
    drain_flatten_fills: u64,
    position_opened_ms: Option<u64>,
    track02_depth_clipped_entries: u64,
    track02_hybrid_hedge_plans: u64,
    track02_carry_holds: u64,
    track02_carry_urgent_flattens: u64,
    last_valid_fx_scales: Option<crate::strategy::pair_basis::FxScaleTriple>,
    current_eval_fx_scales: crate::strategy::pair_basis::FxScaleTriple,
    current_valuation_fx_scales: crate::strategy::pair_basis::FxScaleTriple,
    fx_blocked_entries: u64,
}

impl<'a> ReplayRunner<'a> {
    fn new_with_budgets(
        cfg: &'a BasisReplayConfig,
        shared_primary_budget: Option<SharedBudgetHandle>,
        shared_hedge_budget: Option<SharedBudgetHandle>,
        sym_idx: usize,
    ) -> Result<Self> {
        ensure!(
            cfg.slow_band.is_none(),
            "slow_band requires same-kernel sequential replay"
        );
        let effective_core = effective_core_with_roundtrip_fee_gate(cfg);
        let engine = BasisCoreEngine::new(effective_core, cfg.constraints)?;
        let daily_loss = DailyLossGuard::open(
            None,
            cfg.daily_loss_limit_pct,
            cfg.initial_capital_usd,
            utc_day_from_ms(cfg.window.warmup_start_ms),
        )?;
        let primary_budget = if let Some(shared) = shared_primary_budget {
            Some(shared)
        } else {
            let primary_budget_cfg = cfg.execution_latency.primary_order_budget.or_else(|| {
                cfg.execution_latency
                    .order_budget
                    .map(ReplayLegBudgetConfig::SlidingWindow)
            });
            primary_budget_cfg
                .map(|c| ReplayLegBudget::from_config(c).map(|b| Rc::new(RefCell::new(b))))
                .transpose()?
        };
        let hedge_budget = if let Some(shared) = shared_hedge_budget {
            Some(shared)
        } else {
            let hedge_budget_cfg = cfg.execution_latency.hedge_order_budget.or_else(|| {
                cfg.execution_latency
                    .order_budget
                    .map(ReplayLegBudgetConfig::SlidingWindow)
            });
            hedge_budget_cfg
                .map(|c| ReplayLegBudget::from_config(c).map(|b| Rc::new(RefCell::new(b))))
                .transpose()?
        };
        let dust = cfg
            .constraints
            .primary_step_size
            .min(cfg.constraints.hedge_step_size)
            * Decimal::new(5, 1);
        let jitter_state = cfg
            .execution_latency
            .jitter_seed
            .map(|seed| seed ^ ((sym_idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)));

        Ok(Self {
            cfg,
            engine,
            daily_loss,
            primary_budget,
            hedge_budget,
            depletion: cfg
                .execution_latency
                .enable_book_depletion
                .then(|| BookDepletionState::with_mode(cfg.execution_latency.book_depletion_mode)),
            primary_feed: FeedDelayBuffer::new(cfg.execution_latency.primary_feed_delay_ms),
            hedge_feed: FeedDelayBuffer::new(cfg.execution_latency.hedge_feed_delay_ms),
            pending_legs: Vec::new(),
            pending_cancels: Vec::new(),
            seq_pending_leg2: None,
            entry_cycle: ActiveEntryCycle::default(),
            exit_cycle: ActiveExitCycle::default(),
            orphan_unwind: None,
            last_cancel_or_order_ms: None,
            needs_reconcile: false,
            dust,
            inv_primary: Decimal::ZERO,
            inv_hedge: Decimal::ZERO,
            primary_cost: Decimal::ZERO,
            hedge_cost: Decimal::ZERO,
            ledger: ReplayCashLedger {
                cash_usd: cfg.initial_capital_usd,
                realized_pnl_usd: 0.0_f64,
                fees_usd: 0.0_f64,
                leg_net_cash_usd: [0.0_f64; 2],
                traded_notional_usd: 0.0_f64,
            },
            jitter_state,
            order_delay_jitter_ms: cfg.execution_latency.order_delay_jitter_ms,
            synthetic_rate_limit_until_ms: [0, 0],
            entries_filled: 0,
            exits_filled: 0,
            primary_adl_reduce_only_fills: 0,
            hedge_residual_fills: 0,
            non_reduce_only_residual_orders: 0,
            adl_halt_count: 0,
            oracle_blocked_ticks: 0,
            rate_limit_blocked_entries: 0,
            portfolio_notional_blocked_entries: 0,
            portfolio_downsized_entries: 0,
            latency_blocked_entries: 0,
            delayed_order_misses: 0,
            single_leg_orphans: 0,
            orphan_unwind_fills: 0,
            orphan_unwind_pnl_usd: 0.0,
            orphan_max_hold_ms: 0,
            cancel_in_flight_toxic_fills: 0,
            residual_reserve_blocked_entries: 0,
            drain_flatten_fills: 0,
            position_opened_ms: None,
            track02_depth_clipped_entries: 0,
            track02_hybrid_hedge_plans: 0,
            track02_carry_holds: 0,
            track02_carry_urgent_flattens: 0,
            last_valid_fx_scales: None,
            current_eval_fx_scales: crate::strategy::pair_basis::FxScaleTriple::PARITY,
            current_valuation_fx_scales: crate::strategy::pair_basis::FxScaleTriple::PARITY,
            fx_blocked_entries: 0,
        })
    }

    #[inline]
    fn apply_order_delay_jitter(&mut self, base_delay_ms: u64) -> u64 {
        if self.order_delay_jitter_ms == 0 {
            return base_delay_ms;
        }
        let Some(ref mut state) = self.jitter_state else {
            return base_delay_ms;
        };
        let span = self.order_delay_jitter_ms.saturating_add(1);
        let jitter = splitmix64_next(state) % span;
        base_delay_ms.saturating_add(jitter)
    }

    #[inline]
    fn effective_order_delay_ms(&mut self, leg: PairedLeg) -> u64 {
        let base = match leg {
            PairedLeg::Primary => self.cfg.execution_latency.primary_order_delay_ms,
            PairedLeg::Hedge => self.cfg.execution_latency.hedge_order_delay_ms,
        };
        self.apply_order_delay_jitter(base)
    }

    fn trigger_rate_limit(&mut self, burst: SyntheticRateLimitBurst) {
        record_replay_rate_limit(
            leg_budget_ref(burst.leg, &self.primary_budget, &self.hedge_budget),
            &mut self.synthetic_rate_limit_until_ms,
            burst,
        );
    }

    fn has_active_execution(&self) -> bool {
        !self.pending_legs.is_empty()
            || !self.pending_cancels.is_empty()
            || self.seq_pending_leg2.is_some()
            || self.orphan_unwind.is_some()
    }

    fn leg_params(&self, leg: PairedLeg) -> (Decimal, f64, u64) {
        match leg {
            PairedLeg::Primary => (
                self.cfg.constraints.primary_step_size,
                self.cfg.primary_taker_fee_bps,
                self.cfg.execution_latency.primary_order_delay_ms,
            ),
            PairedLeg::Hedge => (
                self.cfg.constraints.hedge_step_size,
                self.cfg.hedge_taker_fee_bps,
                self.cfg.execution_latency.hedge_order_delay_ms,
            ),
        }
    }

    fn execute_leg_on_frame(
        &mut self,
        leg: PairedLeg,
        frame: &BasisReplayFrame,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        reduce_only: bool,
    ) -> Result<(Decimal, f64, f64)> {
        let raw_book = match leg {
            PairedLeg::Primary => &frame.primary,
            PairedLeg::Hedge => &frame.hedge,
        };
        let (step_size, fee_bps, _) = self.leg_params(leg);
        let settle_scale = match leg {
            PairedLeg::Primary => self.primary_fill_settle_scale(frame, is_buy),
            PairedLeg::Hedge => Decimal::ONE,
        };
        let (leg_pos, leg_cost) = match leg {
            PairedLeg::Primary => (&mut self.inv_primary, &mut self.primary_cost),
            PairedLeg::Hedge => (&mut self.inv_hedge, &mut self.hedge_cost),
        };
        execute_leg_with_depletion(
            leg,
            raw_book,
            self.depletion.as_mut(),
            BookExecParams {
                step_size,
                fee_bps,
                is_buy,
                qty,
                limit_price,
                reduce_only,
                settle_scale,
            },
            leg_pos,
            leg_cost,
            &mut self.ledger,
        )
    }

    fn reconcile_if_idle(&mut self, p_rx_ms: u64, h_rx_ms: u64, now_ms: u64) {
        if !self.has_active_execution() {
            self.engine.reconcile_positions(
                self.inv_primary,
                self.inv_hedge,
                p_rx_ms,
                h_rx_ms,
                now_ms,
            );
            self.needs_reconcile = false;
        }
    }

    fn push_pending_cancel(&mut self, mut pc: PendingCancel) {
        let cancel_delay = self.cfg.execution_latency.cancel_delay_ms;
        // In SequentialBounded mode every order uses single-shot IOC semantics: a miss cancels
        // immediately on venue without resting or entering cancel-in-flight rematching.
        if cancel_delay == 0
            || pc.qty <= Decimal::ZERO
            || self.cfg.execution_latency.execution_mode == ReplayExecutionMode::SequentialBounded
        {
            return;
        }
        let budget = leg_budget_ref(pc.leg, &self.primary_budget, &self.hedge_budget);
        record_replay_leg_cancel(budget, pc.sent_ms);
        pc.ack_ms = pc.sent_ms.saturating_add(cancel_delay);
        self.pending_cancels.push(pc);
    }

    fn arm_orphan_unwind_if_needed(&mut self, now_ms: u64) {
        let net_res = self.inv_primary + self.inv_hedge;
        if net_res.abs() <= self.dust {
            return;
        }
        let need_reduce_long = net_res > Decimal::ZERO;
        let p_matches = (need_reduce_long && self.inv_primary > self.dust)
            || (!need_reduce_long && self.inv_primary < -self.dust);
        let h_matches = (need_reduce_long && self.inv_hedge > self.dust)
            || (!need_reduce_long && self.inv_hedge < -self.dust);
        let orphan_leg = match (p_matches, h_matches) {
            (true, true) => {
                if self.inv_primary.abs() >= self.inv_hedge.abs() {
                    PairedLeg::Primary
                } else {
                    PairedLeg::Hedge
                }
            }
            (true, false) => PairedLeg::Primary,
            (false, true) => PairedLeg::Hedge,
            (false, false) => {
                if self.inv_primary.abs() >= self.inv_hedge.abs() {
                    PairedLeg::Primary
                } else {
                    PairedLeg::Hedge
                }
            }
        };
        let (open_qty, open_fee) = match orphan_leg {
            PairedLeg::Primary => (
                net_res.abs().min(self.inv_primary.abs()),
                if self.entry_cycle.active {
                    self.entry_cycle.primary_open_fee_usd
                } else {
                    0.0
                },
            ),
            PairedLeg::Hedge => (
                net_res.abs().min(self.inv_hedge.abs()),
                if self.entry_cycle.active {
                    self.entry_cycle.hedge_open_fee_usd
                } else {
                    0.0
                },
            ),
        };
        if !self.entry_cycle.orphan_flagged {
            self.single_leg_orphans += 1;
            self.entry_cycle.orphan_flagged = true;
        }
        if self.cfg.execution_latency.orphan_unwind.enabled && self.orphan_unwind.is_none() {
            self.orphan_unwind = Some(ActiveOrphanUnwind {
                leg: orphan_leg,
                detected_ms: now_ms,
                next_attempt_ms: now_ms
                    .saturating_add(self.cfg.execution_latency.orphan_unwind.unwind_delay_ms),
                retries_used: 0,
                remaining_open_qty: open_qty,
                remaining_open_fee_usd: open_fee,
            });
            self.entry_cycle.reset();
        } else if !self.cfg.execution_latency.orphan_unwind.enabled
            && self.cfg.core.residual_policy == ResidualRecoveryPolicy::PreferHedgeVenue
            && self.entry_cycle.active
            && self.entry_cycle.primary_filled > self.dust
            && self.entry_cycle.hedge_filled <= self.dust
        {
            self.entry_cycle.awaiting_hedge_recovery = true;
        } else {
            self.entry_cycle.reset();
        }
    }

    fn finalize_entry_cycle(&mut self, now_ms: u64) {
        if !self.entry_cycle.active {
            return;
        }
        if self.entry_cycle.both_filled(self.dust) && !self.entry_cycle.counted {
            self.entries_filled += 1;
            self.entry_cycle.counted = true;
        }
        if !self.pending_legs.is_empty() || self.seq_pending_leg2.is_some() {
            return;
        }
        if (self.inv_primary + self.inv_hedge).abs() > self.dust
            && self.entry_cycle.any_filled(self.dust)
        {
            self.arm_orphan_unwind_if_needed(now_ms);
        } else {
            self.entry_cycle.reset();
        }
    }

    fn finalize_exit_cycle(&mut self, now_ms: u64) {
        if !self.exit_cycle.active {
            return;
        }
        if self.exit_cycle.both_closed(self.dust) && !self.exit_cycle.counted {
            self.exits_filled += 1;
            self.exit_cycle.counted = true;
        }
        if !self.pending_legs.is_empty() || self.seq_pending_leg2.is_some() {
            return;
        }
        if (self.inv_primary + self.inv_hedge).abs() > self.dust {
            self.arm_orphan_unwind_if_needed(now_ms);
        }
        self.exit_cycle.reset();
    }

    fn dispatch_reduce_only_flatten_leg(
        &mut self,
        leg: PairedLeg,
        frame: &BasisReplayFrame,
        slippage_bps: f64,
        now_ms: u64,
        count_as_drain: bool,
    ) -> Result<bool> {
        let pos = match leg {
            PairedLeg::Primary => self.inv_primary,
            PairedLeg::Hedge => self.inv_hedge,
        };
        if pos.abs() <= self.dust {
            return Ok(false);
        }
        let is_buy = pos < Decimal::ZERO;
        let (step_size, _, base_delay) = self.leg_params(leg);
        let leg_delay = self.apply_order_delay_jitter(base_delay);
        let qty = quantize_step_qty(pos.abs(), step_size).unwrap_or(Decimal::ZERO);
        if qty <= Decimal::ZERO {
            return Ok(false);
        }
        let book = match leg {
            PairedLeg::Primary => &frame.primary,
            PairedLeg::Hedge => &frame.hedge,
        };
        let touch = if is_buy { book.ask_px } else { book.bid_px };
        let Some(limit_price) = replay_protective_limit(touch, is_buy, slippage_bps) else {
            return Ok(false);
        };
        let budget = leg_budget_ref(leg, &self.primary_budget, &self.hedge_budget);
        record_replay_leg_dispatch(budget, now_ms);
        self.last_cancel_or_order_ms = Some(now_ms);
        if leg_delay == 0 {
            let (filled, _, _) =
                self.execute_leg_on_frame(leg, frame, is_buy, qty, limit_price, true)?;
            if filled > Decimal::ZERO {
                if count_as_drain {
                    self.drain_flatten_fills += 1;
                } else {
                    match leg {
                        PairedLeg::Primary => self.primary_adl_reduce_only_fills += 1,
                        PairedLeg::Hedge => self.hedge_residual_fills += 1,
                    }
                }
            } else {
                self.delayed_order_misses += 1;
            }
            self.needs_reconcile = true;
            return Ok(filled > Decimal::ZERO);
        }
        self.pending_legs.push(PendingLegExecution {
            leg,
            exec_at_ms: now_ms.saturating_add(leg_delay),
            is_buy,
            qty,
            limit_price,
            reduce_only: true,
            is_entry: false,
            is_exit: false,
            is_primary_adl_ro: !count_as_drain && leg == PairedLeg::Primary,
            is_hedge_residual: !count_as_drain && leg == PairedLeg::Hedge,
            is_orphan_unwind: false,
            is_sequential_leg2: false,
            is_drain_flatten: count_as_drain,
        });
        Ok(true)
    }

    fn process_adl_shock(&mut self, frame: &BasisReplayFrame, idx: usize) -> Result<()> {
        let primary_settle_scale = self.primary_mtm_scale();
        if apply_adl_shock_on_legs(
            frame,
            idx,
            &self.cfg.constraints,
            self.dust,
            &mut AdlLegState {
                inv_primary: &mut self.inv_primary,
                primary_cost: &mut self.primary_cost,
                inv_hedge: &mut self.inv_hedge,
                hedge_cost: &mut self.hedge_cost,
                ledger: &mut self.ledger,
                primary_settle_scale,
            },
        )? {
            self.needs_reconcile = true;
        }
        Ok(())
    }

    fn process_pending_cancels(&mut self, frame: &BasisReplayFrame) -> Result<()> {
        if self.pending_cancels.is_empty() {
            return Ok(());
        }
        let now_ms = frame.now_ms;
        let drained = std::mem::take(&mut self.pending_cancels);
        let mut still_pending = Vec::with_capacity(drained.len());
        for pc in drained {
            if now_ms >= pc.ack_ms {
                self.needs_reconcile = true;
                continue;
            }
            if now_ms < pc.sent_ms || now_ms < pc.active_from_ms {
                still_pending.push(pc);
                continue;
            }
            let (filled, fee_usd, realized_usd) = self.execute_leg_on_frame(
                pc.leg,
                frame,
                pc.is_buy,
                pc.qty,
                pc.limit_price,
                pc.reduce_only,
            )?;
            if filled > Decimal::ZERO {
                self.cancel_in_flight_toxic_fills += 1;
                self.needs_reconcile = true;
                if pc.was_orphan_unwind {
                    self.orphan_unwind_fills += 1;
                    if let Some(mut uw) = self.orphan_unwind {
                        let prop_open = uw.take_open_fee_usd(filled);
                        self.orphan_unwind_pnl_usd += realized_usd - fee_usd - prop_open;
                        self.orphan_max_hold_ms = self
                            .orphan_max_hold_ms
                            .max(now_ms.saturating_sub(uw.detected_ms));
                        if (self.inv_primary + self.inv_hedge).abs() <= self.dust {
                            self.orphan_unwind = None;
                        } else {
                            self.orphan_unwind = Some(uw);
                        }
                    } else {
                        self.orphan_unwind_pnl_usd += realized_usd - fee_usd;
                    }
                } else if pc.was_entry {
                    if !self.entry_cycle.active {
                        self.entry_cycle = ActiveEntryCycle {
                            active: true,
                            ..ActiveEntryCycle::default()
                        };
                    }
                    self.entry_cycle.record_leg_fill(pc.leg, filled, fee_usd);
                    self.finalize_entry_cycle(now_ms);
                }
            } else {
                still_pending.push(pc);
            }
        }
        self.pending_cancels = still_pending;
        Ok(())
    }

    fn dispatch_sequential_leg2(
        &mut self,
        frame: &BasisReplayFrame,
        tpl: SequentialLeg2Template,
        confirmed_qty: Decimal,
    ) -> Result<()> {
        let now_ms = frame.now_ms;
        let (step2, _, base_delay2) = self.leg_params(tpl.leg);
        let delay2 = self.apply_order_delay_jitter(base_delay2);
        let qty2 = quantize_step_qty(confirmed_qty, step2).unwrap_or(Decimal::ZERO);
        if qty2 <= Decimal::ZERO {
            if tpl.is_entry {
                self.finalize_entry_cycle(now_ms);
            }
            if tpl.is_exit {
                self.finalize_exit_cycle(now_ms);
            }
            return Ok(());
        }
        let budget2 = leg_budget_ref(tpl.leg, &self.primary_budget, &self.hedge_budget);
        record_replay_leg_dispatch(budget2, now_ms);
        self.last_cancel_or_order_ms = Some(now_ms);
        if delay2 == 0 {
            let (filled2, fee2, _) = self.execute_leg_on_frame(
                tpl.leg,
                frame,
                tpl.is_buy,
                qty2,
                tpl.limit_price,
                tpl.reduce_only,
            )?;
            if filled2 > Decimal::ZERO {
                if tpl.is_entry {
                    self.entry_cycle.record_leg_fill(tpl.leg, filled2, fee2);
                }
                if tpl.is_exit {
                    self.exit_cycle.record_leg_close(tpl.leg, filled2);
                }
            } else {
                self.delayed_order_misses += 1;
                if self.cfg.execution_latency.cancel_delay_ms > 0 && tpl.is_entry {
                    self.push_pending_cancel(PendingCancel {
                        leg: tpl.leg,
                        sent_ms: now_ms,
                        ack_ms: 0,
                        active_from_ms: now_ms.saturating_add(1),
                        is_buy: tpl.is_buy,
                        qty: qty2,
                        limit_price: tpl.limit_price,
                        reduce_only: tpl.reduce_only,
                        was_entry: tpl.is_entry,
                        was_orphan_unwind: false,
                    });
                }
            }
        } else {
            self.pending_legs.push(PendingLegExecution {
                leg: tpl.leg,
                exec_at_ms: now_ms.saturating_add(delay2),
                is_buy: tpl.is_buy,
                qty: qty2,
                limit_price: tpl.limit_price,
                reduce_only: tpl.reduce_only,
                is_entry: tpl.is_entry,
                is_exit: tpl.is_exit,
                is_primary_adl_ro: false,
                is_hedge_residual: false,
                is_orphan_unwind: false,
                is_sequential_leg2: true,
                is_drain_flatten: false,
            });
        }
        Ok(())
    }

    fn process_pending_legs(&mut self, frame: &BasisReplayFrame) -> Result<()> {
        if self.pending_legs.is_empty() {
            return Ok(());
        }
        let now_ms = frame.now_ms;
        let drained = std::mem::take(&mut self.pending_legs);
        let mut still_pending = Vec::with_capacity(drained.len());
        let mut settled_any = false;
        let mut seq_followups: Vec<(SequentialLeg2Template, Decimal)> = Vec::new();

        for pend in drained {
            if pend.exec_at_ms > now_ms {
                still_pending.push(pend);
                continue;
            }
            settled_any = true;
            let (filled, fee_usd, realized_usd) = self.execute_leg_on_frame(
                pend.leg,
                frame,
                pend.is_buy,
                pend.qty,
                pend.limit_price,
                pend.reduce_only,
            )?;
            if filled > Decimal::ZERO {
                if pend.is_entry {
                    self.entry_cycle.record_leg_fill(pend.leg, filled, fee_usd);
                    if !pend.is_sequential_leg2
                        && let Some(tpl) = self.seq_pending_leg2.take()
                    {
                        seq_followups.push((tpl, filled));
                    }
                }
                if pend.is_exit {
                    self.exit_cycle.record_leg_close(pend.leg, filled);
                    if !pend.is_sequential_leg2
                        && let Some(tpl) = self.seq_pending_leg2.take()
                    {
                        seq_followups.push((tpl, filled));
                    }
                }
                if pend.is_primary_adl_ro {
                    self.primary_adl_reduce_only_fills += 1;
                }
                if pend.is_hedge_residual {
                    self.hedge_residual_fills += 1;
                    if self.entry_cycle.awaiting_hedge_recovery {
                        self.entry_cycle
                            .record_leg_fill(PairedLeg::Hedge, filled, fee_usd);
                    }
                }
                if pend.is_drain_flatten {
                    self.drain_flatten_fills += 1;
                }
                if pend.is_orphan_unwind {
                    self.orphan_unwind_fills += 1;
                    if let Some(mut uw) = self.orphan_unwind {
                        let prop_open = uw.take_open_fee_usd(filled);
                        self.orphan_unwind_pnl_usd += realized_usd - fee_usd - prop_open;
                        self.orphan_max_hold_ms = self
                            .orphan_max_hold_ms
                            .max(now_ms.saturating_sub(uw.detected_ms));
                        if (self.inv_primary + self.inv_hedge).abs() <= self.dust {
                            self.orphan_unwind = None;
                        } else {
                            uw.retries_used += 1;
                            uw.next_attempt_ms = now_ms.saturating_add(
                                self.cfg.execution_latency.orphan_unwind.retry_interval_ms,
                            );
                            self.orphan_unwind = Some(uw);
                        }
                    } else {
                        self.orphan_unwind_pnl_usd += realized_usd - fee_usd;
                    }
                }
            } else {
                self.delayed_order_misses += 1;
                if pend.is_entry && !pend.is_sequential_leg2 {
                    self.seq_pending_leg2 = None;
                }
                if pend.is_exit && !pend.is_sequential_leg2 {
                    self.seq_pending_leg2 = None;
                }
                if self.cfg.execution_latency.cancel_delay_ms > 0
                    && (pend.is_entry || pend.is_orphan_unwind)
                {
                    self.push_pending_cancel(PendingCancel {
                        leg: pend.leg,
                        sent_ms: now_ms,
                        ack_ms: 0,
                        active_from_ms: now_ms.saturating_add(1),
                        is_buy: pend.is_buy,
                        qty: pend.qty,
                        limit_price: pend.limit_price,
                        reduce_only: pend.reduce_only,
                        was_entry: pend.is_entry,
                        was_orphan_unwind: pend.is_orphan_unwind,
                    });
                }
                if pend.is_orphan_unwind
                    && let Some(mut uw) = self.orphan_unwind
                {
                    uw.retries_used += 1;
                    uw.next_attempt_ms = now_ms
                        .saturating_add(self.cfg.execution_latency.orphan_unwind.retry_interval_ms);
                    self.orphan_unwind = Some(uw);
                }
            }
        }
        self.pending_legs = still_pending;
        for (tpl, qty1) in seq_followups {
            self.dispatch_sequential_leg2(frame, tpl, qty1)?;
        }
        if settled_any {
            self.last_cancel_or_order_ms = Some(now_ms);
            self.needs_reconcile = true;
            self.finalize_entry_cycle(now_ms);
            self.finalize_exit_cycle(now_ms);
        }
        Ok(())
    }

    fn process_orphan_unwind(&mut self, frame: &BasisReplayFrame) -> Result<()> {
        let Some(mut uw) = self.orphan_unwind else {
            return Ok(());
        };
        let now_ms = frame.now_ms;
        let net_res = self.inv_primary + self.inv_hedge;
        if net_res.abs() <= self.dust {
            self.orphan_max_hold_ms = self
                .orphan_max_hold_ms
                .max(now_ms.saturating_sub(uw.detected_ms));
            self.orphan_unwind = None;
            self.needs_reconcile = true;
            return Ok(());
        }
        let held_ms = now_ms.saturating_sub(uw.detected_ms);
        self.orphan_max_hold_ms = self.orphan_max_hold_ms.max(held_ms);

        let policy = self.cfg.execution_latency.orphan_unwind;
        let retries_exhausted = policy.max_retries > 0 && uw.retries_used >= policy.max_retries;
        let timed_out = policy.max_hold_ms > 0 && held_ms > policy.max_hold_ms;
        if retries_exhausted || timed_out {
            self.orphan_unwind = None;
            self.needs_reconcile = true;
            return Ok(());
        }

        if now_ms < uw.next_attempt_ms
            || !self.pending_legs.is_empty()
            || !self.pending_cancels.is_empty()
        {
            return Ok(());
        }

        let (leg_pos_val, book) = match uw.leg {
            PairedLeg::Primary => (self.inv_primary, &frame.primary),
            PairedLeg::Hedge => (self.inv_hedge, &frame.hedge),
        };
        let is_buy = leg_pos_val < Decimal::ZERO;
        let qty = reducible_qty(leg_pos_val, is_buy).min(net_res.abs());
        if qty <= Decimal::ZERO {
            self.orphan_unwind = None;
            self.needs_reconcile = true;
            return Ok(());
        }
        let touch = if is_buy { book.ask_px } else { book.bid_px };
        let Some(base_limit_price) =
            replay_protective_limit(touch, is_buy, policy.protective_limit_bps)
        else {
            return Ok(());
        };
        let step_size = match uw.leg {
            PairedLeg::Primary => self.cfg.constraints.primary_step_size,
            PairedLeg::Hedge => self.cfg.constraints.hedge_step_size,
        };
        let (eff_qty, limit_price, is_post_only) = same_kernel_portfolio::apply_legacy_hybrid_hedge(
            self.cfg.track02_extensions,
            book,
            step_size,
            is_buy,
            qty,
            held_ms,
            base_limit_price,
            &mut self.track02_hybrid_hedge_plans,
        );
        let leg_delay = self.effective_order_delay_ms(uw.leg);
        let budget = leg_budget_ref(uw.leg, &self.primary_budget, &self.hedge_budget);
        record_replay_leg_dispatch(budget, now_ms);
        self.last_cancel_or_order_ms = Some(now_ms);

        if leg_delay == 0 {
            let (filled, fee_usd, realized_usd) = if is_post_only {
                (Decimal::ZERO, 0.0, 0.0)
            } else {
                self.execute_leg_on_frame(uw.leg, frame, is_buy, eff_qty, limit_price, true)?
            };
            if filled > Decimal::ZERO {
                self.orphan_unwind_fills += 1;
                let prop_open = uw.take_open_fee_usd(filled);
                self.orphan_unwind_pnl_usd += realized_usd - fee_usd - prop_open;
                if (self.inv_primary + self.inv_hedge).abs() <= self.dust {
                    self.orphan_unwind = None;
                } else {
                    uw.retries_used += 1;
                    uw.next_attempt_ms = now_ms.saturating_add(policy.retry_interval_ms);
                    self.orphan_unwind = Some(uw);
                }
            } else {
                self.delayed_order_misses += 1;
                if self.cfg.execution_latency.cancel_delay_ms > 0 {
                    self.push_pending_cancel(PendingCancel {
                        leg: uw.leg,
                        sent_ms: now_ms,
                        ack_ms: 0,
                        active_from_ms: now_ms.saturating_add(1),
                        is_buy,
                        qty,
                        limit_price,
                        reduce_only: true,
                        was_entry: false,
                        was_orphan_unwind: true,
                    });
                }
                uw.retries_used += 1;
                uw.next_attempt_ms = now_ms.saturating_add(policy.retry_interval_ms);
                self.orphan_unwind = Some(uw);
            }
            self.needs_reconcile = true;
        } else {
            self.pending_legs.push(PendingLegExecution {
                leg: uw.leg,
                exec_at_ms: now_ms.saturating_add(leg_delay),
                is_buy,
                qty,
                limit_price,
                reduce_only: true,
                is_entry: false,
                is_exit: false,
                is_primary_adl_ro: false,
                is_hedge_residual: false,
                is_orphan_unwind: true,
                is_sequential_leg2: false,
                is_drain_flatten: false,
            });
        }
        Ok(())
    }

    fn maybe_cancel_stale_inflight_entry(
        &mut self,
        now_ms: u64,
        visible_p: &NormalizedLegBook,
        visible_h: &NormalizedLegBook,
        fx_blocked: bool,
    ) {
        let cancel_delay = self.cfg.execution_latency.cancel_delay_ms;
        if cancel_delay == 0
            || self.pending_legs.is_empty()
            || self.entry_cycle.any_filled(self.dust)
        {
            return;
        }
        if !fx_blocked {
            let Ok(pb) = visible_p.bid_px.to_f64().context("pb") else {
                return;
            };
            let Ok(pa) = visible_p.ask_px.to_f64().context("pa") else {
                return;
            };
            let Ok(hb) = visible_h.bid_px.to_f64().context("hb") else {
                return;
            };
            let Ok(ha) = visible_h.ask_px.to_f64().context("ha") else {
                return;
            };
            if pa <= 0.0 || ha <= 0.0 {
                return;
            }
            let req_bp =
                self.engine.config().entry_bp + self.engine.config().total_roundtrip_fee_bps();
            let edge_pos_bp = (hb / pa - 1.0) * 1e4;
            let edge_neg_bp = (pb / ha - 1.0) * 1e4;
            if edge_pos_bp >= req_bp || edge_neg_bp >= req_bp {
                return;
            }
        }

        let drained = std::mem::take(&mut self.pending_legs);
        let mut kept = Vec::with_capacity(drained.len());
        for pend in drained {
            if pend.is_entry && !pend.is_sequential_leg2 && pend.exec_at_ms > now_ms {
                self.push_pending_cancel(PendingCancel {
                    leg: pend.leg,
                    sent_ms: now_ms,
                    ack_ms: 0,
                    active_from_ms: pend.exec_at_ms,
                    is_buy: pend.is_buy,
                    qty: pend.qty,
                    limit_price: pend.limit_price,
                    reduce_only: pend.reduce_only,
                    was_entry: true,
                    was_orphan_unwind: false,
                });
                self.seq_pending_leg2 = None;
            } else {
                kept.push(pend);
            }
        }
        self.pending_legs = kept;
    }

    fn handle_exit_action(
        &mut self,
        frame: &BasisReplayFrame,
        inp: ExitActionInput<'_>,
    ) -> Result<()> {
        let ExitActionInput {
            direction_primary_buy,
            qty,
            primary_limit_px,
            hedge_limit_px,
            timed_out,
            vis_p_rx_ms,
            vis_h_rx_ms,
            funding_clock,
            vis_p,
            vis_h,
        } = inp;
        let now_ms = frame.now_ms;
        let p_delay = self.effective_order_delay_ms(PairedLeg::Primary);
        let h_delay = self.effective_order_delay_ms(PairedLeg::Hedge);

        let close_cap = qty
            .min(reducible_qty(self.inv_primary, direction_primary_buy))
            .min(reducible_qty(self.inv_hedge, !direction_primary_buy));
        let shared_q = if close_cap > Decimal::ZERO {
            quantize_shared_step_qty(
                close_cap,
                self.cfg.constraints.primary_step_size,
                self.cfg.constraints.hedge_step_size,
            )
            .unwrap_or(Decimal::ZERO)
        } else {
            Decimal::ZERO
        };

        if shared_q <= Decimal::ZERO {
            self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
            return Ok(());
        }

        let (primary_limit_px, hedge_limit_px) = if let Some(ext) = self.cfg.track02_extensions {
            match same_kernel_portfolio::apply_legacy_carry_exit(
                ext,
                self.inv_primary,
                funding_clock,
                vis_p,
                vis_h,
                now_ms,
                self.position_opened_ms,
                self.cfg
                    .execution_latency
                    .orphan_unwind
                    .protective_limit_bps,
                direction_primary_buy,
                primary_limit_px,
                hedge_limit_px,
                timed_out || self.engine.last_exit_imminent_funding(),
                &mut self.track02_carry_holds,
                &mut self.track02_carry_urgent_flattens,
            ) {
                Some(pxs) => pxs,
                None => {
                    self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
                    return Ok(());
                }
            }
        } else {
            (primary_limit_px, hedge_limit_px)
        };
        let Some(primary_limit_px) = self.unscale_primary_action_limit(
            &frame.primary,
            direction_primary_buy,
            primary_limit_px,
            true,
        ) else {
            self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
            return Ok(());
        };

        self.exit_cycle = ActiveExitCycle {
            active: true,
            ..ActiveExitCycle::default()
        };

        match self.cfg.execution_latency.execution_mode {
            ReplayExecutionMode::SequentialBounded => {
                let first_leg = self.cfg.execution_latency.sequential_first_leg;
                let (first_buy, first_limit, first_delay, second_leg, second_buy, second_limit) =
                    match first_leg {
                        PairedLeg::Primary => (
                            direction_primary_buy,
                            primary_limit_px,
                            p_delay,
                            PairedLeg::Hedge,
                            !direction_primary_buy,
                            hedge_limit_px,
                        ),
                        PairedLeg::Hedge => (
                            !direction_primary_buy,
                            hedge_limit_px,
                            h_delay,
                            PairedLeg::Primary,
                            direction_primary_buy,
                            primary_limit_px,
                        ),
                    };
                let tpl2 = SequentialLeg2Template {
                    leg: second_leg,
                    is_buy: second_buy,
                    limit_price: second_limit,
                    reduce_only: true,
                    is_entry: false,
                    is_exit: true,
                };
                let b1 = leg_budget_ref(first_leg, &self.primary_budget, &self.hedge_budget);
                record_replay_leg_dispatch(b1, now_ms);
                self.last_cancel_or_order_ms = Some(now_ms);
                if first_delay == 0 {
                    let (filled1, _, _) = self.execute_leg_on_frame(
                        first_leg,
                        frame,
                        first_buy,
                        shared_q,
                        first_limit,
                        true,
                    )?;
                    if filled1 > Decimal::ZERO {
                        self.exit_cycle.record_leg_close(first_leg, filled1);
                        self.dispatch_sequential_leg2(frame, tpl2, filled1)?;
                    } else {
                        self.delayed_order_misses += 1;
                    }
                    self.finalize_exit_cycle(now_ms);
                } else {
                    self.seq_pending_leg2 = Some(tpl2);
                    self.pending_legs.push(PendingLegExecution {
                        leg: first_leg,
                        exec_at_ms: now_ms.saturating_add(first_delay),
                        is_buy: first_buy,
                        qty: shared_q,
                        limit_price: first_limit,
                        reduce_only: true,
                        is_entry: false,
                        is_exit: true,
                        is_primary_adl_ro: false,
                        is_hedge_residual: false,
                        is_orphan_unwind: false,
                        is_sequential_leg2: false,
                        is_drain_flatten: false,
                    });
                }
            }
            ReplayExecutionMode::Simultaneous => {
                record_replay_leg_dispatch(self.primary_budget.as_ref(), now_ms);
                record_replay_leg_dispatch(self.hedge_budget.as_ref(), now_ms);
                self.last_cancel_or_order_ms = Some(now_ms);
                if p_delay == 0 && h_delay == 0 {
                    let p_book = self
                        .depletion
                        .as_mut()
                        .map(|d| d.materialized_book(PairedLeg::Primary, &frame.primary, false))
                        .unwrap_or_else(|| frame.primary.clone());
                    let h_book = self
                        .depletion
                        .as_mut()
                        .map(|d| d.materialized_book(PairedLeg::Hedge, &frame.hedge, false))
                        .unwrap_or_else(|| frame.hedge.clone());
                    let p_exec = if direction_primary_buy {
                        p_book.ask_px
                    } else {
                        p_book.bid_px
                    };
                    let h_exec = if !direction_primary_buy {
                        h_book.ask_px
                    } else {
                        h_book.bid_px
                    };
                    let p_mkt = if direction_primary_buy {
                        primary_limit_px >= p_exec
                    } else {
                        primary_limit_px <= p_exec
                    };
                    let h_mkt = if !direction_primary_buy {
                        hedge_limit_px >= h_exec
                    } else {
                        hedge_limit_px <= h_exec
                    };
                    if p_mkt && h_mkt {
                        let p_vis = p_book
                            .visible_size_within_limit(direction_primary_buy, primary_limit_px);
                        let h_vis = h_book
                            .visible_size_within_limit(!direction_primary_buy, hedge_limit_px);
                        let raw_close = shared_q.min(p_vis).min(h_vis);
                        let close_q = if raw_close > Decimal::ZERO {
                            quantize_shared_step_qty(
                                raw_close,
                                self.cfg.constraints.primary_step_size,
                                self.cfg.constraints.hedge_step_size,
                            )
                            .unwrap_or(Decimal::ZERO)
                        } else {
                            Decimal::ZERO
                        };
                        if close_q > Decimal::ZERO
                            && let (Some(p_vwap), Some(h_vwap)) = (
                                p_book.vwap_within_limit(
                                    direction_primary_buy,
                                    primary_limit_px,
                                    close_q,
                                ),
                                h_book.vwap_within_limit(
                                    !direction_primary_buy,
                                    hedge_limit_px,
                                    close_q,
                                ),
                            )
                        {
                            let p_settle =
                                self.primary_fill_settle_scale(frame, direction_primary_buy);
                            let p_exec_px = p_vwap
                                .checked_mul(p_settle)
                                .context("primary exit settlement FX overflow")?;
                            fill_leg_at_touch(
                                &mut self.inv_primary,
                                &mut self.primary_cost,
                                &mut self.ledger,
                                LegTouchFill {
                                    leg: PairedLeg::Primary,
                                    is_buy: direction_primary_buy,
                                    qty: close_q,
                                    exec_px: p_exec_px,
                                    fee_bps: self.cfg.primary_taker_fee_bps,
                                    count_traded_notional: true,
                                },
                            )?;
                            fill_leg_at_touch(
                                &mut self.inv_hedge,
                                &mut self.hedge_cost,
                                &mut self.ledger,
                                LegTouchFill {
                                    leg: PairedLeg::Hedge,
                                    is_buy: !direction_primary_buy,
                                    qty: close_q,
                                    exec_px: h_vwap,
                                    fee_bps: self.cfg.hedge_taker_fee_bps,
                                    count_traded_notional: true,
                                },
                            )?;
                            if let Some(dep) = self.depletion.as_mut() {
                                dep.record_fill(
                                    PairedLeg::Primary,
                                    &frame.primary,
                                    direction_primary_buy,
                                    close_q,
                                );
                                dep.record_fill(
                                    PairedLeg::Hedge,
                                    &frame.hedge,
                                    !direction_primary_buy,
                                    close_q,
                                );
                            }
                            self.exit_cycle
                                .record_leg_close(PairedLeg::Primary, close_q);
                            self.exit_cycle.record_leg_close(PairedLeg::Hedge, close_q);
                        }
                    }
                    self.finalize_exit_cycle(now_ms);
                } else {
                    if p_delay == 0 {
                        let (filled_p, _, _) = self.execute_leg_on_frame(
                            PairedLeg::Primary,
                            frame,
                            direction_primary_buy,
                            shared_q,
                            primary_limit_px,
                            true,
                        )?;
                        if filled_p > Decimal::ZERO {
                            self.exit_cycle
                                .record_leg_close(PairedLeg::Primary, filled_p);
                        } else {
                            self.delayed_order_misses += 1;
                        }
                    } else {
                        self.pending_legs.push(PendingLegExecution {
                            leg: PairedLeg::Primary,
                            exec_at_ms: now_ms.saturating_add(p_delay),
                            is_buy: direction_primary_buy,
                            qty: shared_q,
                            limit_price: primary_limit_px,
                            reduce_only: true,
                            is_entry: false,
                            is_exit: true,
                            is_primary_adl_ro: false,
                            is_hedge_residual: false,
                            is_orphan_unwind: false,
                            is_sequential_leg2: false,
                            is_drain_flatten: false,
                        });
                    }
                    if h_delay == 0 {
                        let (filled_h, _, _) = self.execute_leg_on_frame(
                            PairedLeg::Hedge,
                            frame,
                            !direction_primary_buy,
                            shared_q,
                            hedge_limit_px,
                            true,
                        )?;
                        if filled_h > Decimal::ZERO {
                            self.exit_cycle.record_leg_close(PairedLeg::Hedge, filled_h);
                        } else {
                            self.delayed_order_misses += 1;
                        }
                    } else {
                        self.pending_legs.push(PendingLegExecution {
                            leg: PairedLeg::Hedge,
                            exec_at_ms: now_ms.saturating_add(h_delay),
                            is_buy: !direction_primary_buy,
                            qty: shared_q,
                            limit_price: hedge_limit_px,
                            reduce_only: true,
                            is_entry: false,
                            is_exit: true,
                            is_primary_adl_ro: false,
                            is_hedge_residual: false,
                            is_orphan_unwind: false,
                            is_sequential_leg2: false,
                            is_drain_flatten: false,
                        });
                    }
                    self.finalize_exit_cycle(now_ms);
                }
            }
        }
        self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
        Ok(())
    }

    fn handle_entry_action(
        &mut self,
        frame: &BasisReplayFrame,
        inp: EntryActionInput<'_>,
        portfolio_entry_allow: Option<
            &dyn Fn(
                PortfolioEntryCandidate<'_>,
            ) -> crate::strategy::sequential_basis::PortfolioEntryGateDecision,
        >,
    ) -> Result<bool> {
        let EntryActionInput {
            in_warmup,
            in_drain,
            pm,
            hm,
            direction_primary_buy,
            qty,
            primary_limit_px,
            hedge_limit_px,
            raw_edge_bp,
            req_edge_bp,
            vis_p_rx_ms,
            vis_h_rx_ms,
            vis_p,
            vis_h,
        } = inp;
        let now_ms = frame.now_ms;
        if in_warmup || in_drain || qty <= Decimal::ZERO {
            self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
            return Ok(false);
        }

        let cooldown_blocked = self.cfg.execution_latency.cancel_delay_ms > 0
            && self.last_cancel_or_order_ms.is_some_and(|t| {
                now_ms < t.saturating_add(self.cfg.execution_latency.cancel_delay_ms)
            });
        if cooldown_blocked {
            self.latency_blocked_entries += 1;
            self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
            return Ok(false);
        }

        let mut qty = if let Some(ext) = self.cfg.track02_extensions {
            match same_kernel_portfolio::apply_legacy_l2_depth_clip(
                same_kernel_portfolio::LegacyL2DepthClipInput {
                    ext,
                    constraints: self.cfg.constraints,
                    direction_primary_buy,
                    primary_book: vis_p,
                    hedge_book: vis_h,
                    primary_limit_px,
                    hedge_limit_px,
                    qty,
                },
                &mut self.track02_depth_clipped_entries,
            ) {
                Some(q) => q,
                None => {
                    self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
                    return Ok(false);
                }
            }
        } else {
            qty
        };

        let candidate_usd = qty.to_f64().unwrap_or(f64::MAX)
            * primary_limit_px
                .max(hedge_limit_px)
                .to_f64()
                .unwrap_or(pm.max(hm));

        if let Some(cap) = self
            .cfg
            .execution_latency
            .max_worst_case_residual_notional_usd
        {
            let unclosed_residual_usd = (self.inv_primary + self.inv_hedge)
                .abs()
                .to_f64()
                .unwrap_or(f64::MAX)
                * pm.max(hm);
            let inflight_usd = pending_cancel_notional_usd(
                &self.pending_cancels,
                &self.pending_legs,
                pm,
                hm,
                self.primary_mtm_scale().to_f64().unwrap_or(1.0),
            );
            if unclosed_residual_usd + inflight_usd + candidate_usd > cap {
                self.residual_reserve_blocked_entries += 1;
                self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
                return Ok(false);
            }
        }

        let mut portfolio_downsized = false;
        if let Some(allow_fn) = portfolio_entry_allow {
            match self.apply_portfolio_entry_gate(
                allow_fn,
                frame,
                pm,
                hm,
                vis_p,
                vis_h,
                direction_primary_buy,
                &mut qty,
                primary_limit_px,
                hedge_limit_px,
                candidate_usd,
                raw_edge_bp,
                req_edge_bp,
            ) {
                Ok(downsized) => portfolio_downsized = downsized,
                Err(()) => {
                    self.portfolio_notional_blocked_entries += 1;
                    self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
                    return Ok(false);
                }
            }
        }

        let Some(primary_limit_px) = self.unscale_primary_action_limit(
            &frame.primary,
            direction_primary_buy,
            primary_limit_px,
            false,
        ) else {
            self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
            return Ok(false);
        };

        let budget_allowed = now_ms >= self.synthetic_rate_limit_until_ms[0]
            && now_ms >= self.synthetic_rate_limit_until_ms[1]
            && admit_replay_entry_budget(
                self.primary_budget.as_ref(),
                self.hedge_budget.as_ref(),
                now_ms,
            );
        if !budget_allowed {
            self.rate_limit_blocked_entries += 1;
            self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
            return Ok(false);
        }

        let p_delay = self.effective_order_delay_ms(PairedLeg::Primary);
        let h_delay = self.effective_order_delay_ms(PairedLeg::Hedge);
        if portfolio_downsized {
            self.portfolio_downsized_entries += 1;
        }
        self.entry_cycle = ActiveEntryCycle {
            active: true,
            ..ActiveEntryCycle::default()
        };

        match self.cfg.execution_latency.execution_mode {
            ReplayExecutionMode::SequentialBounded => {
                let first_leg = self.cfg.execution_latency.sequential_first_leg;
                let (first_buy, first_limit, first_delay, second_leg, second_buy, second_limit) =
                    match first_leg {
                        PairedLeg::Primary => (
                            direction_primary_buy,
                            primary_limit_px,
                            p_delay,
                            PairedLeg::Hedge,
                            !direction_primary_buy,
                            hedge_limit_px,
                        ),
                        PairedLeg::Hedge => (
                            !direction_primary_buy,
                            hedge_limit_px,
                            h_delay,
                            PairedLeg::Primary,
                            direction_primary_buy,
                            primary_limit_px,
                        ),
                    };
                let tpl2 = SequentialLeg2Template {
                    leg: second_leg,
                    is_buy: second_buy,
                    limit_price: second_limit,
                    reduce_only: false,
                    is_entry: true,
                    is_exit: false,
                };
                let b1 = leg_budget_ref(first_leg, &self.primary_budget, &self.hedge_budget);
                record_replay_leg_dispatch(b1, now_ms);
                self.last_cancel_or_order_ms = Some(now_ms);

                if first_delay == 0 {
                    let (filled1, fee1, _) = self.execute_leg_on_frame(
                        first_leg,
                        frame,
                        first_buy,
                        qty,
                        first_limit,
                        false,
                    )?;
                    if filled1 > Decimal::ZERO {
                        self.entry_cycle.record_leg_fill(first_leg, filled1, fee1);
                        self.dispatch_sequential_leg2(frame, tpl2, filled1)?;
                    } else if self.cfg.execution_latency.cancel_delay_ms > 0 {
                        self.push_pending_cancel(PendingCancel {
                            leg: first_leg,
                            sent_ms: now_ms,
                            ack_ms: 0,
                            active_from_ms: now_ms.saturating_add(1),
                            is_buy: first_buy,
                            qty,
                            limit_price: first_limit,
                            reduce_only: false,
                            was_entry: true,
                            was_orphan_unwind: false,
                        });
                    }
                    self.finalize_entry_cycle(now_ms);
                } else {
                    self.seq_pending_leg2 = Some(tpl2);
                    self.pending_legs.push(PendingLegExecution {
                        leg: first_leg,
                        exec_at_ms: now_ms.saturating_add(first_delay),
                        is_buy: first_buy,
                        qty,
                        limit_price: first_limit,
                        reduce_only: false,
                        is_entry: true,
                        is_exit: false,
                        is_primary_adl_ro: false,
                        is_hedge_residual: false,
                        is_orphan_unwind: false,
                        is_sequential_leg2: false,
                        is_drain_flatten: false,
                    });
                }
            }
            ReplayExecutionMode::Simultaneous => {
                record_replay_leg_dispatch(self.primary_budget.as_ref(), now_ms);
                record_replay_leg_dispatch(self.hedge_budget.as_ref(), now_ms);
                self.last_cancel_or_order_ms = Some(now_ms);
                if p_delay == 0 && h_delay == 0 {
                    let p_book = self
                        .depletion
                        .as_mut()
                        .map(|d| d.materialized_book(PairedLeg::Primary, &frame.primary, false))
                        .unwrap_or_else(|| frame.primary.clone());
                    let h_book = self
                        .depletion
                        .as_mut()
                        .map(|d| d.materialized_book(PairedLeg::Hedge, &frame.hedge, false))
                        .unwrap_or_else(|| frame.hedge.clone());
                    let p_exec = if direction_primary_buy {
                        p_book.ask_px
                    } else {
                        p_book.bid_px
                    };
                    let h_exec = if !direction_primary_buy {
                        h_book.ask_px
                    } else {
                        h_book.bid_px
                    };
                    let p_mkt = if direction_primary_buy {
                        primary_limit_px >= p_exec
                    } else {
                        primary_limit_px <= p_exec
                    };
                    let h_mkt = if !direction_primary_buy {
                        hedge_limit_px >= h_exec
                    } else {
                        hedge_limit_px <= h_exec
                    };
                    if p_mkt && h_mkt {
                        let p_vis = p_book
                            .visible_size_within_limit(direction_primary_buy, primary_limit_px);
                        let h_vis = h_book
                            .visible_size_within_limit(!direction_primary_buy, hedge_limit_px);
                        let raw_fill = qty.min(p_vis).min(h_vis);
                        let fill_q = if raw_fill > Decimal::ZERO {
                            quantize_shared_step_qty(
                                raw_fill,
                                self.cfg.constraints.primary_step_size,
                                self.cfg.constraints.hedge_step_size,
                            )
                            .unwrap_or(Decimal::ZERO)
                        } else {
                            Decimal::ZERO
                        };
                        if fill_q > Decimal::ZERO
                            && let (Some(p_vwap), Some(h_vwap)) = (
                                p_book.vwap_within_limit(
                                    direction_primary_buy,
                                    primary_limit_px,
                                    fill_q,
                                ),
                                h_book.vwap_within_limit(
                                    !direction_primary_buy,
                                    hedge_limit_px,
                                    fill_q,
                                ),
                            )
                        {
                            let p_settle =
                                self.primary_fill_settle_scale(frame, direction_primary_buy);
                            let p_exec_px = p_vwap
                                .checked_mul(p_settle)
                                .context("primary entry settlement FX overflow")?;
                            let p_fees_before = self.ledger.fees_usd;
                            fill_leg_at_touch(
                                &mut self.inv_primary,
                                &mut self.primary_cost,
                                &mut self.ledger,
                                LegTouchFill {
                                    leg: PairedLeg::Primary,
                                    is_buy: direction_primary_buy,
                                    qty: fill_q,
                                    exec_px: p_exec_px,
                                    fee_bps: self.cfg.primary_taker_fee_bps,
                                    count_traded_notional: true,
                                },
                            )?;
                            let p_fee = self.ledger.fees_usd - p_fees_before;
                            let h_fees_before = self.ledger.fees_usd;
                            fill_leg_at_touch(
                                &mut self.inv_hedge,
                                &mut self.hedge_cost,
                                &mut self.ledger,
                                LegTouchFill {
                                    leg: PairedLeg::Hedge,
                                    is_buy: !direction_primary_buy,
                                    qty: fill_q,
                                    exec_px: h_vwap,
                                    fee_bps: self.cfg.hedge_taker_fee_bps,
                                    count_traded_notional: true,
                                },
                            )?;
                            let h_fee = self.ledger.fees_usd - h_fees_before;
                            if let Some(dep) = self.depletion.as_mut() {
                                dep.record_fill(
                                    PairedLeg::Primary,
                                    &frame.primary,
                                    direction_primary_buy,
                                    fill_q,
                                );
                                dep.record_fill(
                                    PairedLeg::Hedge,
                                    &frame.hedge,
                                    !direction_primary_buy,
                                    fill_q,
                                );
                            }
                            self.entry_cycle
                                .record_leg_fill(PairedLeg::Primary, fill_q, p_fee);
                            self.entry_cycle
                                .record_leg_fill(PairedLeg::Hedge, fill_q, h_fee);
                        }
                    } else if self.cfg.execution_latency.cancel_delay_ms > 0 {
                        if !p_mkt {
                            self.push_pending_cancel(PendingCancel {
                                leg: PairedLeg::Primary,
                                sent_ms: now_ms,
                                ack_ms: 0,
                                active_from_ms: now_ms.saturating_add(1),
                                is_buy: direction_primary_buy,
                                qty,
                                limit_price: primary_limit_px,
                                reduce_only: false,
                                was_entry: true,
                                was_orphan_unwind: false,
                            });
                        }
                        if !h_mkt {
                            self.push_pending_cancel(PendingCancel {
                                leg: PairedLeg::Hedge,
                                sent_ms: now_ms,
                                ack_ms: 0,
                                active_from_ms: now_ms.saturating_add(1),
                                is_buy: !direction_primary_buy,
                                qty,
                                limit_price: hedge_limit_px,
                                reduce_only: false,
                                was_entry: true,
                                was_orphan_unwind: false,
                            });
                        }
                    }
                    self.finalize_entry_cycle(now_ms);
                } else {
                    if p_delay == 0 {
                        let (filled_p, fee_p, _) = self.execute_leg_on_frame(
                            PairedLeg::Primary,
                            frame,
                            direction_primary_buy,
                            qty,
                            primary_limit_px,
                            false,
                        )?;
                        if filled_p > Decimal::ZERO {
                            self.entry_cycle
                                .record_leg_fill(PairedLeg::Primary, filled_p, fee_p);
                        } else {
                            self.delayed_order_misses += 1;
                            if self.cfg.execution_latency.cancel_delay_ms > 0 {
                                self.push_pending_cancel(PendingCancel {
                                    leg: PairedLeg::Primary,
                                    sent_ms: now_ms,
                                    ack_ms: 0,
                                    active_from_ms: now_ms.saturating_add(1),
                                    is_buy: direction_primary_buy,
                                    qty,
                                    limit_price: primary_limit_px,
                                    reduce_only: false,
                                    was_entry: true,
                                    was_orphan_unwind: false,
                                });
                            }
                        }
                    } else {
                        self.pending_legs.push(PendingLegExecution {
                            leg: PairedLeg::Primary,
                            exec_at_ms: now_ms.saturating_add(p_delay),
                            is_buy: direction_primary_buy,
                            qty,
                            limit_price: primary_limit_px,
                            reduce_only: false,
                            is_entry: true,
                            is_exit: false,
                            is_primary_adl_ro: false,
                            is_hedge_residual: false,
                            is_orphan_unwind: false,
                            is_sequential_leg2: false,
                            is_drain_flatten: false,
                        });
                    }
                    if h_delay == 0 {
                        let (filled_h, fee_h, _) = self.execute_leg_on_frame(
                            PairedLeg::Hedge,
                            frame,
                            !direction_primary_buy,
                            qty,
                            hedge_limit_px,
                            false,
                        )?;
                        if filled_h > Decimal::ZERO {
                            self.entry_cycle
                                .record_leg_fill(PairedLeg::Hedge, filled_h, fee_h);
                        } else {
                            self.delayed_order_misses += 1;
                            if self.cfg.execution_latency.cancel_delay_ms > 0 {
                                self.push_pending_cancel(PendingCancel {
                                    leg: PairedLeg::Hedge,
                                    sent_ms: now_ms,
                                    ack_ms: 0,
                                    active_from_ms: now_ms.saturating_add(1),
                                    is_buy: !direction_primary_buy,
                                    qty,
                                    limit_price: hedge_limit_px,
                                    reduce_only: false,
                                    was_entry: true,
                                    was_orphan_unwind: false,
                                });
                            }
                        }
                    } else {
                        self.pending_legs.push(PendingLegExecution {
                            leg: PairedLeg::Hedge,
                            exec_at_ms: now_ms.saturating_add(h_delay),
                            is_buy: !direction_primary_buy,
                            qty,
                            limit_price: hedge_limit_px,
                            reduce_only: false,
                            is_entry: true,
                            is_exit: false,
                            is_primary_adl_ro: false,
                            is_hedge_residual: false,
                            is_orphan_unwind: false,
                            is_sequential_leg2: false,
                            is_drain_flatten: false,
                        });
                    }
                    self.finalize_entry_cycle(now_ms);
                }
            }
        }
        self.reconcile_if_idle(vis_p_rx_ms, vis_h_rx_ms, now_ms);
        Ok(true)
    }
}

struct ReplaySession<'a> {
    cfg: &'a BasisReplayConfig,
    runner: ReplayRunner<'a>,
    pending_bursts: VecDeque<SyntheticRateLimitBurst>,
    prev_ms: u64,
    first_eval_ms: Option<u64>,
    last_eval_ms: Option<u64>,
    prev_eval_ms: Option<u64>,
    max_eval_gap_ms: u64,
    warmup_ticks: u64,
    eval_ticks: u64,
    drain_ticks: u64,
    residual_since_ms: Option<u64>,
    max_unplanned_residual_ms: u64,
    peak_gross_notional_usd: f64,
    last_primary: Option<NormalizedLegBook>,
    last_hedge: Option<NormalizedLegBook>,
    last_pm: f64,
    last_hm: f64,
    last_mid_eq_delta_by_leg: (f64, f64),
    frame_count: usize,
}

impl<'a> ReplaySession<'a> {
    fn new(
        cfg: &'a BasisReplayConfig,
        shared_hedge_budget: Option<SharedBudgetHandle>,
        sym_idx: usize,
    ) -> Result<Self> {
        cfg.validate()?;
        same_kernel_helpers::require_legacy_compatible(cfg)?;
        ensure!(
            cfg.execution_latency.decision_interval_ms.is_none(),
            "an independent decision clock requires the same-kernel evaluator"
        );
        Ok(Self {
            cfg,
            runner: ReplayRunner::new_with_budgets(cfg, None, shared_hedge_budget, sym_idx)?,
            pending_bursts: SyntheticRateLimitBurst::scheduled(
                &cfg.execution_latency.synthetic_rate_limit_bursts,
            ),
            prev_ms: 0,
            first_eval_ms: None,
            last_eval_ms: None,
            prev_eval_ms: None,
            max_eval_gap_ms: 0,
            warmup_ticks: 0,
            eval_ticks: 0,
            drain_ticks: 0,
            residual_since_ms: None,
            max_unplanned_residual_ms: 0,
            peak_gross_notional_usd: 0.0,
            last_primary: None,
            last_hedge: None,
            last_pm: 0.0,
            last_hm: 0.0,
            last_mid_eq_delta_by_leg: (0.0, 0.0),
            frame_count: 0,
        })
    }

    #[inline]
    fn current_gross_notional_usd(&self) -> f64 {
        self.runner.inv_primary.abs().to_f64().unwrap_or(0.0) * self.last_pm
            + self.runner.inv_hedge.abs().to_f64().unwrap_or(0.0) * self.last_hm
    }

    /// Entry-cost filled gross notional (`|inv_primary|*primary_cost + |inv_hedge|*hedge_cost`)
    /// plus worst-case in-flight entry and un-acked cancel-entry notional (MTM-drift-invariant).
    #[inline]
    fn current_entry_reserved_gross_notional_usd(&self) -> f64 {
        let p_scale = self.runner.primary_mtm_scale().to_f64().unwrap_or(1.0);
        let scale_px = |leg: PairedLeg, limit: Decimal| {
            limit.to_f64().map_or(
                match leg {
                    PairedLeg::Primary => self.last_pm,
                    PairedLeg::Hedge => self.last_hm,
                },
                |raw| match leg {
                    PairedLeg::Primary => raw * p_scale,
                    PairedLeg::Hedge => raw,
                },
            )
        };
        let mut total = self.runner.inv_primary.abs().to_f64().unwrap_or(0.0)
            * self.runner.primary_cost.to_f64().unwrap_or(0.0)
            + self.runner.inv_hedge.abs().to_f64().unwrap_or(0.0)
                * self.runner.hedge_cost.to_f64().unwrap_or(0.0);
        for pend in &self.runner.pending_legs {
            if !pend.is_entry {
                continue;
            }
            let q = pend.qty.to_f64().unwrap_or(0.0);
            total += q * scale_px(pend.leg, pend.limit_price);
            if !pend.is_sequential_leg2
                && let Some(tpl2) = self.runner.seq_pending_leg2
                && tpl2.is_entry
            {
                total += q * scale_px(tpl2.leg, tpl2.limit_price);
            }
        }
        for pc in &self.runner.pending_cancels {
            if !pc.was_entry {
                continue;
            }
            total += pc.qty.to_f64().unwrap_or(0.0) * scale_px(pc.leg, pc.limit_price);
        }
        total
    }

    #[inline]
    fn current_mid_equity_delta_by_leg(&self) -> (f64, f64) {
        self.last_mid_eq_delta_by_leg
    }

    fn step_frame(
        &mut self,
        frame: &BasisReplayFrame,
        portfolio_entry_allow: Option<
            &dyn Fn(
                PortfolioEntryCandidate<'_>,
            ) -> crate::strategy::sequential_basis::PortfolioEntryGateDecision,
        >,
    ) -> Result<bool> {
        let idx = self.frame_count;
        self.frame_count += 1;
        let now_ms = frame.now_ms;
        ensure!(now_ms > 0, "frame {idx}: now_ms must be > 0");
        ensure!(
            now_ms >= self.cfg.window.warmup_start_ms && now_ms <= self.cfg.window.drain_end_ms,
            "frame {idx}: timestamp {now_ms} outside [warmup_start_ms, drain_end_ms]"
        );
        if self.prev_ms > 0 {
            ensure!(
                now_ms > self.prev_ms,
                "frame {idx}: non-increasing timestamp {now_ms} <= {}",
                self.prev_ms
            );
        }
        self.prev_ms = now_ms;

        while let Some(burst) = SyntheticRateLimitBurst::next_due(&mut self.pending_bursts, now_ms)
        {
            self.runner.trigger_rate_limit(burst);
        }

        let in_warmup = now_ms < self.cfg.window.eval_start_ms;
        let in_drain = now_ms > self.cfg.window.eval_end_ms;
        if in_warmup {
            self.warmup_ticks += 1;
        } else if in_drain {
            self.drain_ticks += 1;
        } else {
            self.eval_ticks += 1;
            if self.first_eval_ms.is_none() {
                self.first_eval_ms = Some(now_ms);
            }
            if let Some(prev_eval) = self.prev_eval_ms {
                self.max_eval_gap_ms = self.max_eval_gap_ms.max(now_ms.saturating_sub(prev_eval));
            }
            self.prev_eval_ms = Some(now_ms);
            self.last_eval_ms = Some(now_ms);
        }

        ensure!(
            frame.primary.bid_px > Decimal::ZERO
                && frame.primary.ask_px > frame.primary.bid_px
                && frame.hedge.bid_px > Decimal::ZERO
                && frame.hedge.ask_px > frame.hedge.bid_px,
            "frame {idx}: primary and hedge books must have positive non-crossed top prices"
        );

        let mut fx_res = self.runner.observe_frame_fx(frame);
        let p_mid_dec = (frame.primary.bid_px + frame.primary.ask_px)
            * Decimal::new(5, 1)
            * self.runner.primary_mtm_scale();
        let h_mid_dec = (frame.hedge.bid_px + frame.hedge.ask_px) * Decimal::new(5, 1);
        let pm = p_mid_dec.to_f64().context("primary mid overflow")?;
        let hm = h_mid_dec.to_f64().context("hedge mid overflow")?;

        let fed_p = self
            .runner
            .primary_feed
            .push_and_advance(now_ms, &frame.primary);
        let fed_h = self
            .runner
            .hedge_feed
            .push_and_advance(now_ms, &frame.hedge);
        if let Some(dep) = self.runner.depletion.as_mut() {
            dep.sync_frame(&frame.primary, &frame.hedge);
        }

        self.runner.process_adl_shock(frame, idx)?;
        self.runner.process_pending_cancels(frame)?;
        self.runner.process_pending_legs(frame)?;
        self.runner.process_orphan_unwind(frame)?;

        if let (Some(vp), Some(vh)) = (&fed_p, &fed_h) {
            let mut cancel_fx = fx_res;
            let eval_vp = replay_fx::scale_replay_primary_book(vp, &mut cancel_fx);
            self.runner.maybe_cancel_stale_inflight_entry(
                now_ms,
                &eval_vp,
                vh,
                cancel_fx.entry_block_reason.is_some(),
            );
        }

        let gross_ntl = self.runner.inv_primary.abs().to_f64().unwrap_or(0.0) * pm
            + self.runner.inv_hedge.abs().to_f64().unwrap_or(0.0) * hm;
        self.peak_gross_notional_usd = self.peak_gross_notional_usd.max(gross_ntl);

        let mtm_unrealized_p = (p_mid_dec - self.runner.primary_cost) * self.runner.inv_primary;
        let mtm_unrealized_h = (h_mid_dec - self.runner.hedge_cost) * self.runner.inv_hedge;
        let eq_delta = self.runner.ledger.realized_pnl_usd - self.runner.ledger.fees_usd
            + mtm_unrealized_p.to_f64().unwrap_or(0.0)
            + mtm_unrealized_h.to_f64().unwrap_or(0.0);
        let equity_usd = self.cfg.initial_capital_usd + eq_delta;
        ensure!(
            equity_usd.is_finite(),
            "frame {idx}: equity became non-finite"
        );
        let _ = self
            .runner
            .daily_loss
            .check(equity_usd, utc_day_from_ms(now_ms));

        if in_drain
            && self.cfg.execution_latency.drain_flatten_positions
            && !self.runner.has_active_execution()
            && (self.runner.inv_primary.abs() > self.runner.dust
                || self.runner.inv_hedge.abs() > self.runner.dust)
        {
            let drain_slip = self.cfg.core.slippage_bps.max(
                self.cfg
                    .execution_latency
                    .orphan_unwind
                    .protective_limit_bps,
            );
            let p_rx = frame.primary.receipt_ms;
            let h_rx = frame.hedge.receipt_ms;
            let _ = self.runner.dispatch_reduce_only_flatten_leg(
                PairedLeg::Primary,
                frame,
                drain_slip,
                now_ms,
                true,
            )?;
            let _ = self.runner.dispatch_reduce_only_flatten_leg(
                PairedLeg::Hedge,
                frame,
                drain_slip,
                now_ms,
                true,
            )?;
            self.runner.reconcile_if_idle(p_rx, h_rx, now_ms);
        }

        let mut entry_admitted = false;
        if !self.runner.has_active_execution()
            && let (Some(raw_vp), Some(raw_vh)) = (fed_p, fed_h)
        {
            let vis_p = if self.cfg.execution_latency.primary_feed_delay_ms == 0
                && let Some(dep) = self.runner.depletion.as_mut()
            {
                dep.materialized_book(PairedLeg::Primary, &raw_vp, true)
            } else {
                raw_vp
            };
            let vis_h = if self.cfg.execution_latency.hedge_feed_delay_ms == 0
                && let Some(dep) = self.runner.depletion.as_mut()
            {
                dep.materialized_book(PairedLeg::Hedge, &raw_vh, true)
            } else {
                raw_vh
            };
            let vis_p_rx = vis_p.receipt_ms;
            let vis_h_rx = vis_h.receipt_ms;
            if self.runner.needs_reconcile {
                self.runner.reconcile_if_idle(vis_p_rx, vis_h_rx, now_ms);
            }

            let prev_oracle_blocks = self.runner.engine.counters.oracle_blocked_entries;
            let eval_p = self.runner.eval_primary_book(&vis_p, &mut fx_res);
            let action = self.runner.engine.on_books_with_context(
                crate::strategy::basis_core::BasisCoreBooksInput {
                    now_ms,
                    primary: &eval_p,
                    hedge: &vis_h,
                    daily_loss: &self.runner.daily_loss,
                    primary_lease_ok: frame.primary_lease_ok,
                    reference_oracle_px: frame.reference_oracle_px,
                    regime: frame.regime,
                },
                BasisMarketContext {
                    funding_clock: frame.funding_clock,
                    reference_oracles: None,
                    hedge_rtt_ms: frame.hedge_rtt_ms,
                    realized_vol_bps_per_sqrt_s: frame.realized_vol_bps_per_sqrt_s,
                    entry_block_reason: fx_res.entry_block_reason,
                    corrupt_fx_fallback: fx_res.corrupt_fx_fallback,
                    block_voluntary_exit: fx_res.block_voluntary_exit,
                    ..BasisMarketContext::default()
                },
            );
            if self.runner.engine.counters.oracle_blocked_entries > prev_oracle_blocks {
                self.runner.oracle_blocked_ticks += 1;
            }

            let action = if matches!(
                action,
                BasisCoreAction::Hold { .. } | BasisCoreAction::EnterPairIoc { .. }
            ) && let Some((dir_p_buy, u_qty, p_px, h_px)) =
                same_kernel_portfolio::evaluate_legacy_independent_carry_urgent_exit(
                    self.cfg.track02_extensions,
                    self.cfg.constraints,
                    self.runner.inv_primary,
                    self.runner.inv_hedge,
                    frame.funding_clock,
                    &eval_p,
                    &vis_h,
                    now_ms,
                    self.runner.position_opened_ms,
                    self.cfg
                        .execution_latency
                        .orphan_unwind
                        .protective_limit_bps,
                ) {
                BasisCoreAction::ExitPairIoc {
                    direction_primary_buy: dir_p_buy,
                    qty: u_qty,
                    primary_limit_px: p_px,
                    hedge_limit_px: h_px,
                    timed_out: true,
                }
            } else {
                action
            };

            match action {
                BasisCoreAction::Hold { reason } => {
                    if reason == "cross_stablecoin_fx_blocked" {
                        self.runner.fx_blocked_entries += 1;
                    }
                }
                BasisCoreAction::HaltAndFlatten { .. } => {
                    self.runner.adl_halt_count += 1;
                    let halt_slip = self.cfg.core.slippage_bps.max(
                        self.cfg
                            .execution_latency
                            .orphan_unwind
                            .protective_limit_bps,
                    );
                    let _ = self.runner.dispatch_reduce_only_flatten_leg(
                        PairedLeg::Primary,
                        frame,
                        halt_slip,
                        now_ms,
                        false,
                    )?;
                    let _ = self.runner.dispatch_reduce_only_flatten_leg(
                        PairedLeg::Hedge,
                        frame,
                        halt_slip,
                        now_ms,
                        false,
                    )?;
                    self.runner.reconcile_if_idle(vis_p_rx, vis_h_rx, now_ms);
                }
                BasisCoreAction::EmergencyReducePrimary {
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                } => {
                    if let Some(limit_price) = self.runner.unscale_primary_action_limit(
                        &frame.primary,
                        is_buy,
                        limit_price,
                        reduce_only,
                    ) {
                        if !reduce_only {
                            self.runner.non_reduce_only_residual_orders += 1;
                        }
                        record_replay_leg_dispatch(self.runner.primary_budget.as_ref(), now_ms);
                        self.runner.last_cancel_or_order_ms = Some(now_ms);
                        let delay = self.runner.effective_order_delay_ms(PairedLeg::Primary);
                        if delay == 0 {
                            let (filled, _, _) = self.runner.execute_leg_on_frame(
                                PairedLeg::Primary,
                                frame,
                                is_buy,
                                qty,
                                limit_price,
                                reduce_only,
                            )?;
                            if filled > Decimal::ZERO && reduce_only {
                                self.runner.primary_adl_reduce_only_fills += 1;
                            }
                            self.runner.reconcile_if_idle(vis_p_rx, vis_h_rx, now_ms);
                        } else {
                            self.runner.pending_legs.push(PendingLegExecution {
                                leg: PairedLeg::Primary,
                                exec_at_ms: now_ms.saturating_add(delay),
                                is_buy,
                                qty,
                                limit_price,
                                reduce_only,
                                is_entry: false,
                                is_exit: false,
                                is_primary_adl_ro: reduce_only,
                                is_hedge_residual: false,
                                is_orphan_unwind: false,
                                is_sequential_leg2: false,
                                is_drain_flatten: false,
                            });
                        }
                    } else {
                        self.runner.reconcile_if_idle(vis_p_rx, vis_h_rx, now_ms);
                    }
                }
                BasisCoreAction::EmergencyReduceHedge {
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                } => {
                    if !reduce_only {
                        self.runner.non_reduce_only_residual_orders += 1;
                    }
                    record_replay_leg_dispatch(self.runner.hedge_budget.as_ref(), now_ms);
                    self.runner.last_cancel_or_order_ms = Some(now_ms);
                    let delay = self.runner.effective_order_delay_ms(PairedLeg::Hedge);
                    if delay == 0 {
                        let (filled, fee_usd, _) = self.runner.execute_leg_on_frame(
                            PairedLeg::Hedge,
                            frame,
                            is_buy,
                            qty,
                            limit_price,
                            reduce_only,
                        )?;
                        if filled > Decimal::ZERO {
                            self.runner.hedge_residual_fills += 1;
                            if self.runner.entry_cycle.awaiting_hedge_recovery {
                                self.runner.entry_cycle.record_leg_fill(
                                    PairedLeg::Hedge,
                                    filled,
                                    fee_usd,
                                );
                                self.runner.finalize_entry_cycle(now_ms);
                            }
                        }
                        self.runner.reconcile_if_idle(vis_p_rx, vis_h_rx, now_ms);
                    } else {
                        self.runner.pending_legs.push(PendingLegExecution {
                            leg: PairedLeg::Hedge,
                            exec_at_ms: now_ms.saturating_add(delay),
                            is_buy,
                            qty,
                            limit_price,
                            reduce_only,
                            is_entry: false,
                            is_exit: false,
                            is_primary_adl_ro: false,
                            is_hedge_residual: true,
                            is_orphan_unwind: false,
                            is_sequential_leg2: false,
                            is_drain_flatten: false,
                        });
                    }
                }
                BasisCoreAction::ExitPairIoc {
                    direction_primary_buy,
                    qty,
                    primary_limit_px,
                    hedge_limit_px,
                    timed_out,
                } => {
                    self.runner.handle_exit_action(
                        frame,
                        ExitActionInput {
                            direction_primary_buy,
                            qty,
                            primary_limit_px,
                            hedge_limit_px,
                            timed_out,
                            vis_p_rx_ms: vis_p_rx,
                            vis_h_rx_ms: vis_h_rx,
                            funding_clock: frame.funding_clock,
                            vis_p: &eval_p,
                            vis_h: &vis_h,
                        },
                    )?;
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
                    entry_admitted = self.runner.handle_entry_action(
                        frame,
                        EntryActionInput {
                            in_warmup,
                            in_drain,
                            pm,
                            hm,
                            direction_primary_buy,
                            qty,
                            primary_limit_px,
                            hedge_limit_px,
                            raw_edge_bp,
                            req_edge_bp,
                            vis_p_rx_ms: vis_p_rx,
                            vis_h_rx_ms: vis_h_rx,
                            vis_p: &eval_p,
                            vis_h: &vis_h,
                        },
                        portfolio_entry_allow,
                    )?;
                }
            }
        }

        if (self.runner.inv_primary + self.runner.inv_hedge).abs() > self.runner.dust {
            let start = *self.residual_since_ms.get_or_insert(now_ms);
            self.max_unplanned_residual_ms = self
                .max_unplanned_residual_ms
                .max(now_ms.saturating_sub(start));
        } else {
            self.residual_since_ms = None;
        }

        let post_gross_ntl = self.runner.inv_primary.abs().to_f64().unwrap_or(0.0) * pm
            + self.runner.inv_hedge.abs().to_f64().unwrap_or(0.0) * hm;
        self.peak_gross_notional_usd = self.peak_gross_notional_usd.max(post_gross_ntl);
        self.last_pm = pm;
        self.last_hm = hm;
        self.last_mid_eq_delta_by_leg =
            self.runner.mid_equity_delta_by_leg_at(p_mid_dec, h_mid_dec);
        self.last_primary = Some(frame.primary.clone());
        self.last_hedge = Some(frame.hedge.clone());
        if self.runner.inv_primary.is_zero() && self.runner.inv_hedge.is_zero() {
            self.runner.position_opened_ms = None;
        } else if self.runner.position_opened_ms.is_none() && now_ms > 0 {
            self.runner.position_opened_ms = Some(now_ms);
        }
        Ok(entry_admitted)
    }

    fn finalize(
        mut self,
    ) -> Result<(
        BasisReplayReport,
        same_kernel_portfolio::PortfolioSymbolFinishStats,
    )> {
        let finish_stats = same_kernel_portfolio::PortfolioSymbolFinishStats {
            portfolio_notional_blocked_entries: self.runner.portfolio_notional_blocked_entries,
            portfolio_downsized_entries: self.runner.portfolio_downsized_entries,
        };
        let report = build_basis_replay_report(FinalizeReportInput {
            cfg: self.cfg,
            frame_count: self.frame_count,
            warmup_ticks: self.warmup_ticks,
            eval_ticks: self.eval_ticks,
            drain_ticks: self.drain_ticks,
            first_eval_ms: self.first_eval_ms,
            last_eval_ms: self.last_eval_ms,
            max_eval_gap_ms: self.max_eval_gap_ms,
            max_unplanned_residual_ms: self.max_unplanned_residual_ms,
            peak_gross_notional_usd: self.peak_gross_notional_usd,
            dust: self.runner.dust,
            inv_primary: self.runner.inv_primary,
            inv_hedge: self.runner.inv_hedge,
            primary_cost: self.runner.primary_cost,
            hedge_cost: self.runner.hedge_cost,
            ledger: &self.runner.ledger,
            daily_loss: &self.runner.daily_loss,
            depletion: self.runner.depletion.as_mut(),
            last_primary: self.last_primary.as_ref(),
            last_hedge: self.last_hedge.as_ref(),
            entries_filled: self.runner.entries_filled,
            exits_filled: self.runner.exits_filled,
            primary_adl_reduce_only_fills: self.runner.primary_adl_reduce_only_fills,
            hedge_residual_fills: self.runner.hedge_residual_fills,
            non_reduce_only_residual_orders: self.runner.non_reduce_only_residual_orders,
            adl_halt_count: self.runner.adl_halt_count,
            oracle_blocked_ticks: self.runner.oracle_blocked_ticks,
            rate_limit_blocked_entries: self.runner.rate_limit_blocked_entries,
            latency_blocked_entries: self.runner.latency_blocked_entries,
            delayed_order_misses: self.runner.delayed_order_misses,
            single_leg_orphans: self.runner.single_leg_orphans,
            orphan_unwind_fills: self.runner.orphan_unwind_fills,
            orphan_unwind_pnl_usd: self.runner.orphan_unwind_pnl_usd,
            orphan_max_hold_ms: self.runner.orphan_max_hold_ms,
            cancel_in_flight_toxic_fills: self.runner.cancel_in_flight_toxic_fills,
            passive_leg1: None,
            terminal_drain_verified: None,
            residual_reserve_blocked_entries: self.runner.residual_reserve_blocked_entries,
            drain_flatten_fills: self.runner.drain_flatten_fills,
            toxicity_blocked_entries: self.runner.engine.counters.toxicity_blocked_entries,
            track02_depth_clipped_entries: self.runner.track02_depth_clipped_entries,
            track02_hybrid_hedge_plans: self.runner.track02_hybrid_hedge_plans,
            track02_carry_holds: self.runner.track02_carry_holds,
            track02_carry_urgent_flattens: self.runner.track02_carry_urgent_flattens,
            funding_attribution: None,
            funding_evidence_complete: Some(
                self.runner.ledger.traded_notional_usd == 0.0
                    && self.peak_gross_notional_usd == 0.0
                    && self.runner.inv_primary.is_zero()
                    && self.runner.inv_hedge.is_zero(),
            ),
            fx_blocked_entries: self.runner.fx_blocked_entries,
            primary_terminal_fx: self.runner.current_valuation_fx_scales,
        })?;
        Ok((report, finish_stats))
    }
}

struct FinalizeReportInput<'a> {
    cfg: &'a BasisReplayConfig,
    frame_count: usize,
    warmup_ticks: u64,
    eval_ticks: u64,
    drain_ticks: u64,
    first_eval_ms: Option<u64>,
    last_eval_ms: Option<u64>,
    max_eval_gap_ms: u64,
    max_unplanned_residual_ms: u64,
    peak_gross_notional_usd: f64,
    dust: Decimal,
    inv_primary: Decimal,
    inv_hedge: Decimal,
    primary_cost: Decimal,
    hedge_cost: Decimal,
    ledger: &'a ReplayCashLedger,
    daily_loss: &'a DailyLossGuard,
    depletion: Option<&'a mut BookDepletionState>,
    last_primary: Option<&'a NormalizedLegBook>,
    last_hedge: Option<&'a NormalizedLegBook>,
    entries_filled: u64,
    exits_filled: u64,
    primary_adl_reduce_only_fills: u64,
    hedge_residual_fills: u64,
    non_reduce_only_residual_orders: u64,
    adl_halt_count: u64,
    oracle_blocked_ticks: u64,
    rate_limit_blocked_entries: u64,
    latency_blocked_entries: u64,
    delayed_order_misses: u64,
    single_leg_orphans: u64,
    orphan_unwind_fills: u64,
    orphan_unwind_pnl_usd: f64,
    orphan_max_hold_ms: u64,
    cancel_in_flight_toxic_fills: u64,
    passive_leg1: Option<same_kernel_passive::PassiveLeg1Attribution>,
    terminal_drain_verified: Option<bool>,
    residual_reserve_blocked_entries: u64,
    drain_flatten_fills: u64,
    toxicity_blocked_entries: u64,
    track02_depth_clipped_entries: u64,
    track02_hybrid_hedge_plans: u64,
    track02_carry_holds: u64,
    track02_carry_urgent_flattens: u64,
    funding_attribution: Option<FundingTimelineAttribution>,
    funding_evidence_complete: Option<bool>,
    fx_blocked_entries: u64,
    primary_terminal_fx: crate::strategy::pair_basis::FxScaleTriple,
}

fn build_basis_replay_report(inp: FinalizeReportInput<'_>) -> Result<BasisReplayReport> {
    ensure!(inp.frame_count > 0, "basis replay frames must not be empty");
    let (observed_eval_span_ms, effective_max_eval_gap_ms) =
        if let (Some(first), Some(last)) = (inp.first_eval_ms, inp.last_eval_ms) {
            let lead_gap = first.saturating_sub(inp.cfg.window.eval_start_ms);
            let tail_gap = inp.cfg.window.eval_end_ms.saturating_sub(last);
            (
                last.saturating_sub(first),
                inp.max_eval_gap_ms.max(lead_gap).max(tail_gap),
            )
        } else {
            (0, inp.cfg.window.eval_duration_ms())
        };
    let is_full_10h_continuous = inp.cfg.window.is_full_10h_continuous()
        && inp.eval_ticks >= 2
        && observed_eval_span_ms >= FULL_10H_CONTINUOUS_MS
        && effective_max_eval_gap_ms <= DEFAULT_MAX_CONTINUOUS_EVAL_GAP_MS;

    let net_cash_usd = inp.ledger.realized_pnl_usd - inp.ledger.fees_usd;
    let net_per_roundtrip_usd =
        (inp.exits_filled > 0).then(|| net_cash_usd / (inp.exits_filled as f64));
    let net_to_fee_ratio = (inp.ledger.fees_usd > 0.0).then(|| net_cash_usd / inp.ledger.fees_usd);
    let net_per_notional_bps = (inp.ledger.traded_notional_usd > 0.0)
        .then(|| (net_cash_usd / inp.ledger.traded_notional_usd) * 10_000.0);

    let last_primary = inp.last_primary.expect("frames checked non-empty");
    let last_hedge = inp.last_hedge.expect("frames checked non-empty");
    let mut dep_opt = inp.depletion;
    let mut eval_terminal_leg = |leg: PairedLeg,
                                 inv: Decimal,
                                 avg_cost: Decimal,
                                 raw_book: &NormalizedLegBook,
                                 fee_bps: f64|
     -> (f64, bool) {
        if inv.abs() <= inp.dust {
            return (0.0, true);
        }
        let eff_book = dep_opt
            .as_deref_mut()
            .map(|d| d.materialized_book(leg, raw_book, false))
            .unwrap_or_else(|| raw_book.clone());
        let inv_abs = inv.abs();
        let (raw_close_px, avail_sz, close_sign) = if inv > Decimal::ZERO {
            (eff_book.bid_px, eff_book.bid_sz, Decimal::ONE)
        } else {
            (eff_book.ask_px, eff_book.ask_sz, -Decimal::ONE)
        };
        let close_scale = if leg == PairedLeg::Primary {
            inp.primary_terminal_fx
                .for_primary_side(inv < Decimal::ZERO)
        } else {
            Decimal::ONE
        };
        let close_px = raw_close_px * close_scale;
        let closable = avail_sz + inp.dust >= inv_abs;
        let gross = (inv_abs * (close_px - avg_cost) * close_sign)
            .to_f64()
            .unwrap_or(0.0);
        let close_ntl = (inv_abs * close_px).to_f64().unwrap_or(0.0);
        let exit_fee = close_ntl * (fee_bps / 10_000.0);
        (gross - exit_fee, closable)
    };
    let (mtm_p, closable_p) = eval_terminal_leg(
        PairedLeg::Primary,
        inp.inv_primary,
        inp.primary_cost,
        last_primary,
        inp.cfg.primary_taker_fee_bps,
    );
    let (mtm_h, closable_h) = eval_terminal_leg(
        PairedLeg::Hedge,
        inp.inv_hedge,
        inp.hedge_cost,
        last_hedge,
        inp.cfg.hedge_taker_fee_bps,
    );
    let terminal_mtm_unrealized_usd = mtm_p + mtm_h;
    let terminal_net_equity_delta_usd = net_cash_usd + terminal_mtm_unrealized_usd;
    let terminal_closable_l1 = closable_p && closable_h;

    Ok(BasisReplayReport {
        decision_interval_ms: inp.cfg.execution_latency.decision_interval_ms,
        eval_duration_ms: inp.cfg.window.eval_duration_ms(),
        observed_eval_span_ms,
        max_eval_gap_ms: effective_max_eval_gap_ms,
        is_full_10h_continuous,
        warmup_ticks: inp.warmup_ticks,
        eval_ticks: inp.eval_ticks,
        drain_ticks: inp.drain_ticks,
        entries_filled: inp.entries_filled,
        exits_filled: inp.exits_filled,
        primary_adl_reduce_only_fills: inp.primary_adl_reduce_only_fills,
        hedge_residual_fills: inp.hedge_residual_fills,
        non_reduce_only_residual_orders: inp.non_reduce_only_residual_orders,
        adl_halt_count: inp.adl_halt_count,
        oracle_blocked_ticks: inp.oracle_blocked_ticks,
        max_unplanned_residual_ms: inp.max_unplanned_residual_ms,
        realized_pnl_usd: inp.ledger.realized_pnl_usd,
        fees_usd: inp.ledger.fees_usd,
        net_cash_usd,
        peak_gross_notional_usd: inp.peak_gross_notional_usd,
        terminal_inv_primary: inp.inv_primary.to_f64().unwrap_or(0.0),
        terminal_inv_hedge: inp.inv_hedge.to_f64().unwrap_or(0.0),
        daily_loss_risk_scale_end: inp.daily_loss.risk_scale(),
        traded_notional_usd: inp.ledger.traded_notional_usd,
        net_per_roundtrip_usd,
        net_to_fee_ratio,
        net_per_notional_bps,
        rate_limit_blocked_entries: inp.rate_limit_blocked_entries,
        latency_blocked_entries: inp.latency_blocked_entries,
        delayed_order_misses: inp.delayed_order_misses,
        single_leg_orphans: inp.single_leg_orphans,
        orphan_unwind_fills: inp.orphan_unwind_fills,
        orphan_unwind_pnl_usd: inp.orphan_unwind_pnl_usd,
        orphan_max_hold_ms: inp.orphan_max_hold_ms,
        cancel_in_flight_toxic_fills: inp.cancel_in_flight_toxic_fills,
        passive_leg1: inp.passive_leg1,
        episode_ledger: None,
        cycle_ledger: None,
        terminal_drain_verified: inp.terminal_drain_verified,
        residual_reserve_blocked_entries: inp.residual_reserve_blocked_entries,
        drain_flatten_fills: inp.drain_flatten_fills,
        terminal_avg_cost_primary: inp.primary_cost.to_f64().unwrap_or(0.0),
        terminal_avg_cost_hedge: inp.hedge_cost.to_f64().unwrap_or(0.0),
        terminal_mtm_unrealized_usd,
        terminal_net_equity_delta_usd,
        terminal_closable_l1,
        toxicity_blocked_entries: inp.toxicity_blocked_entries,
        track02_depth_clipped_entries: inp.track02_depth_clipped_entries,
        track02_hybrid_hedge_plans: inp.track02_hybrid_hedge_plans,
        track02_carry_holds: inp.track02_carry_holds,
        track02_carry_urgent_flattens: inp.track02_carry_urgent_flattens,
        funding_attribution: inp.funding_attribution,
        funding_evidence_complete: inp.funding_evidence_complete,
        fx_blocked_entries: inp.fx_blocked_entries,
    })
}

/// Run a continuous cross-venue basis replay across `warmup -> eval -> drain` without
/// resetting inventory, equity, or `DailyLossGuard`.
pub fn run_continuous_basis_replay(
    cfg: &BasisReplayConfig,
    frames: &[BasisReplayFrame],
) -> Result<BasisReplayReport> {
    ensure!(!frames.is_empty(), "basis replay frames must not be empty");
    let mut session = ReplaySession::new(cfg, None, 0)?;
    for frame in frames {
        let _ = session.step_frame(frame, None)?;
    }
    Ok(session.finalize()?.0)
}

/// Convert compiled `PerpFrame` snapshots into paired `BasisReplayFrame`s for `BasisCoreEngine`.
pub fn basis_frames_from_perp_frames(
    frames: &[PerpFrame],
    primary_leg: usize,
    primary_base_per_contract: Decimal,
    hedge_base_per_contract: Decimal,
    default_regime: SessionRegime,
) -> Result<Vec<BasisReplayFrame>> {
    ensure!(primary_leg <= 1, "primary_leg must be 0 or 1");
    ensure!(
        primary_base_per_contract > Decimal::ZERO && hedge_base_per_contract > Decimal::ZERO,
        "base_per_contract multipliers must be > 0"
    );
    let conv_cfg = PerpFrameConvertCfg {
        primary_leg,
        primary_base_per_contract,
        hedge_base_per_contract,
        default_regime,
        use_dynamic_session_regime: false,
    };
    convert_perp_frames(
        frames,
        conv_cfg,
        PerpFrameCursor::new(0, u64::MAX),
        ["UNKNOWN"; 2],
    )
}

fn load_basis_tape_inputs(
    config_path: &Path,
    tape_path: &Path,
) -> Result<(BasisReplayConfig, Vec<BasisReplayFrame>)> {
    ensure!(
        config_path.is_file(),
        "config file '{}' does not exist or is not a file",
        config_path.display()
    );
    let raw_cfg = fs::read_to_string(config_path)
        .with_context(|| format!("read basis config '{}'", config_path.display()))?;
    let cfg: BasisReplayConfig = serde_json::from_str(&raw_cfg)
        .with_context(|| format!("parse BasisReplayConfig '{}'", config_path.display()))?;
    cfg.validate()?;
    let basis_frames = same_kernel_helpers::load_and_filter_basis_frames(
        tape_path,
        &cfg,
        &["UNKNOWN".to_owned(), "UNKNOWN".to_owned()],
    )?;
    Ok((cfg, basis_frames))
}

/// Offline CLI loader and evaluator for `cross_venue basis-replay <CONFIG> <TAPE>`.
/// Sequential configurations use the same kernel as the live strategy.
pub fn run_basis_tape_file(config_path: &Path, tape_path: &Path) -> Result<BasisReplayReport> {
    let (cfg, basis_frames) = load_basis_tape_inputs(config_path, tape_path)?;
    match cfg.execution_latency.execution_mode {
        ReplayExecutionMode::SequentialBounded => run_same_kernel_basis_replay(&cfg, &basis_frames),
        ReplayExecutionMode::Simultaneous => run_continuous_basis_replay(&cfg, &basis_frames),
    }
}

/// Legacy single-symbol replay loader & evaluator behind `cross_venue basis-replay --legacy-replay`.
pub fn run_basis_tape_file_legacy(
    config_path: &Path,
    tape_path: &Path,
) -> Result<BasisReplayReport> {
    let (cfg, basis_frames) = load_basis_tape_inputs(config_path, tape_path)?;
    run_continuous_basis_replay(&cfg, &basis_frames)
}

/// One symbol stream entry inside [`PortfolioReplayManifest`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortfolioSymbolSpec {
    pub symbol: String,
    pub venue_pair: String,
    pub config_path: PathBuf,
    pub tape_path: PathBuf,
    #[serde(default)]
    pub max_notional_usd_override: Option<f64>,
    #[serde(default)]
    pub clip_usd_override: Option<f64>,
    #[serde(default)]
    pub base_imr_fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_hours_imr_multiplier: Option<f64>,
}

impl PortfolioSymbolSpec {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.symbol.trim().is_empty() && !self.venue_pair.trim().is_empty(),
            "portfolio manifest entry symbol and venue_pair must be non-empty"
        );
        if let Some(v) = self.max_notional_usd_override {
            ensure!(
                v.is_finite() && v > 0.0,
                "portfolio manifest entry '{}' max_notional_usd_override must be finite and > 0",
                self.symbol
            );
        }
        if let Some(v) = self.clip_usd_override {
            ensure!(
                v.is_finite() && v > 0.0,
                "portfolio manifest entry '{}' clip_usd_override must be finite and > 0",
                self.symbol
            );
        }
        if let Some(imr) = self.base_imr_fraction {
            ensure!(
                imr.is_finite() && imr > 0.0 && imr <= 1.0,
                "portfolio manifest entry '{}' base_imr_fraction must be in (0, 1]",
                self.symbol
            );
        }
        flat_ranking::validate_symbol_off_hours_mult(&self.symbol, self.off_hours_imr_multiplier)?;
        Ok(())
    }

    pub fn apply_overrides(&self, cfg: &mut BasisReplayConfig) -> Result<()> {
        if let Some(clip) = self.clip_usd_override {
            cfg.core.clip_usd = clip;
        }
        if let Some(max_n) = self.max_notional_usd_override {
            cfg.core.max_notional_usd = max_n;
            if cfg.core.max_total_notional_usd < max_n {
                cfg.core.max_total_notional_usd = max_n;
            }
            if self.clip_usd_override.is_none() && cfg.core.clip_usd > max_n {
                cfg.core.clip_usd = max_n;
            }
        }
        cfg.validate()
    }
}

/// High-water L1 quota & portfolio gross headroom priority admission gate.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PortfolioQuotaPriorityConfig {
    /// Shared L1 quota utilization threshold in percent (`0.0..=100.0`, default `70.0`).
    pub high_water_pct: f64,
    /// Remaining portfolio gross notional headroom fraction threshold (`0.0..=1.0`, default `0.20`).
    pub notional_reserve_frac: f64,
    /// Extra net edge in bps required above `req_edge_bp` when in high-water or reserve zone.
    pub high_water_extra_edge_bps: f64,
}

impl Default for PortfolioQuotaPriorityConfig {
    fn default() -> Self {
        Self {
            high_water_pct: 70.0,
            notional_reserve_frac: 0.20,
            high_water_extra_edge_bps: 3.0,
        }
    }
}

impl PortfolioQuotaPriorityConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.high_water_pct.is_finite() && (0.0..=100.0).contains(&self.high_water_pct),
            "quota_priority.high_water_pct must be finite and in [0, 100]"
        );
        ensure!(
            self.notional_reserve_frac.is_finite()
                && (0.0..=1.0).contains(&self.notional_reserve_frac),
            "quota_priority.notional_reserve_frac must be finite and in [0, 1]"
        );
        ensure!(
            self.high_water_extra_edge_bps.is_finite() && self.high_water_extra_edge_bps >= 0.0,
            "quota_priority.high_water_extra_edge_bps must be finite and >= 0"
        );
        Ok(())
    }
}

/// Manifest driving a chronological multi-symbol shared-L1-quota portfolio replay.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortfolioReplayManifest {
    /// Executable digest checked by the sealed gateway before invoking this replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluator_sha256: Option<String>,
    #[serde(default)]
    pub shared_hedge_budget: Option<ReplayLegBudgetConfig>,
    /// Optional combined paired gross notional cap (`sum(|inv_primary|*pm + |inv_hedge|*hm) <= cap`).
    #[serde(default)]
    pub portfolio_max_gross_notional_usd: Option<f64>,
    /// Optional opt-in synthetic exchange HTTP 429 burst events (default empty).
    #[serde(default)]
    pub synthetic_rate_limit_bursts: Vec<SyntheticRateLimitBurst>,
    /// Optional opt-in high-water shared quota & gross-headroom priority gate (default `None`).
    #[serde(default)]
    pub quota_priority: Option<PortfolioQuotaPriorityConfig>,
    /// Optional opt-in Track 02 [`EdgePerQuotaAllocator`] cross-symbol quota gate.
    #[serde(default)]
    pub track02_allocator: Option<EdgePerQuotaConfig>,
    /// Optional preregistered cumulative trial floor shared with `aleph-sealed-eval`.
    #[serde(default)]
    pub min_m_cum_trials: Option<u64>,
    /// Opt-in remaining-headroom & partial-allocator clip downsizing matching live M16B (default `false`).
    #[serde(default)]
    pub allow_remaining_headroom_downsizing: bool,
    /// Optional opt-in per-venue leverage & margin-utilization risk caps (default `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue_risk_caps: Option<ReplayPortfolioVenueCapsConfig>,
    /// Opt-in funding-carry-adjusted `EdgePerQuotaAllocator` scoring & imminent settlement guard
    /// (default disabled for bit-identical legacy replay).
    #[serde(default)]
    pub funding_carry_ranking: crate::strategy::basis_funding_ranking::FundingCarryRankingConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flat_ranking_mode: Option<ReplayFlatRankingMode>,
    pub entries: Vec<PortfolioSymbolSpec>,
}

impl PortfolioReplayManifest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.entries.is_empty(),
            "portfolio replay manifest requires at least one symbol entry"
        );
        if let Some(digest) = &self.evaluator_sha256 {
            ensure!(
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "evaluator_sha256 must be 64 lowercase hexadecimal characters"
            );
        }
        if let Some(budget) = &self.shared_hedge_budget {
            budget.validate()?;
        }
        if let Some(cap) = self.portfolio_max_gross_notional_usd {
            ensure!(
                cap.is_finite() && cap > 0.0,
                "portfolio_max_gross_notional_usd must be finite and > 0"
            );
        }
        for burst in &self.synthetic_rate_limit_bursts {
            burst.validate()?;
        }
        if let Some(qp) = &self.quota_priority {
            qp.validate()?;
        }
        if let Some(vc) = &self.venue_risk_caps {
            vc.validate()?;
        }
        self.funding_carry_ranking.validate()?;
        flat_ranking::validate_manifest_flat_ranking(
            self.flat_ranking_mode,
            self.track02_allocator.is_some(),
        )?;
        if let Some(m) = self.min_m_cum_trials {
            ensure!(m > 0, "min_m_cum_trials must be > 0");
        }
        for entry in &self.entries {
            entry.validate()?;
        }
        Ok(())
    }
}

pub use same_kernel_portfolio::{PortfolioBasisReplayReport, PortfolioSymbolResult};

enum BasisTapeStream {
    Ndjson {
        path: PathBuf,
        reader: BufReader<File>,
        line: String,
        line_no: usize,
        frame_idx: usize,
        cursor: Box<PerpFrameCursor>,
        seen_non_empty: bool,
        default_regime: SessionRegime,
        use_dynamic_session_regime: bool,
        leg_settlement_currencies: [String; 2],
        yielded: usize,
    },
    VecFrames {
        frames: std::vec::IntoIter<BasisReplayFrame>,
    },
}

impl BasisTapeStream {
    fn open(
        path: &Path,
        cfg: &BasisReplayConfig,
        fallback_currencies: [String; 2],
    ) -> Result<Self> {
        ensure!(
            path.is_file(),
            "tape file '{}' does not exist or is not a file",
            path.display()
        );
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            let basis_frames =
                same_kernel_helpers::load_and_filter_basis_frames(path, cfg, &fallback_currencies)?;
            return Ok(Self::VecFrames {
                frames: basis_frames.into_iter(),
            });
        }
        let file =
            File::open(path).with_context(|| format!("open NDJSON tape '{}'", path.display()))?;
        Ok(Self::Ndjson {
            path: path.to_path_buf(),
            reader: BufReader::new(file),
            line: String::new(),
            line_no: 0,
            frame_idx: 0,
            cursor: Box::new(PerpFrameCursor::new(
                cfg.window.warmup_start_ms,
                cfg.window.drain_end_ms,
            )),
            seen_non_empty: false,
            default_regime: cfg.tape_session_regime,
            use_dynamic_session_regime: cfg.use_dynamic_session_regime,
            leg_settlement_currencies: fallback_currencies,
            yielded: 0,
        })
    }

    fn next_frame(&mut self) -> Result<Option<BasisReplayFrame>> {
        match self {
            Self::VecFrames { frames } => Ok(frames.next()),
            Self::Ndjson {
                path,
                reader,
                line,
                line_no,
                frame_idx,
                cursor,
                seen_non_empty,
                default_regime,
                use_dynamic_session_regime,
                leg_settlement_currencies,
                yielded,
            } => loop {
                line.clear();
                let bytes = reader.read_line(line).with_context(|| {
                    format!("read line {} of '{}'", *line_no + 1, path.display())
                })?;
                if bytes == 0 {
                    cursor.require_delivered()?;
                    ensure!(
                        *yielded > 0,
                        "no paired basis frames inside configured replay window for '{}'",
                        path.display()
                    );
                    return Ok(None);
                }
                *line_no += 1;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let is_first_non_empty = !*seen_non_empty;
                *seen_non_empty = true;
                if is_first_non_empty
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
                    && val.get("pair").is_some()
                    && val.get("legs").is_none()
                {
                    same_kernel_helpers::merge_pair_header_currencies(
                        &val,
                        leg_settlement_currencies,
                    );
                    continue;
                }
                let (perp_frame, fx_quote) = replay_fx::parse_ndjson_perp_line(trimmed)
                    .with_context(|| {
                        format!(
                            "parse PerpFrame on line {} of '{}'",
                            *line_no,
                            path.display()
                        )
                    })?;
                let idx = *frame_idx;
                *frame_idx += 1;
                if let Some(bf) = perp_frame_to_basis_frame(
                    &perp_frame,
                    idx,
                    cursor,
                    PerpFrameConvertCfg {
                        primary_leg: 0,
                        primary_base_per_contract: Decimal::ONE,
                        hedge_base_per_contract: Decimal::ONE,
                        default_regime: *default_regime,
                        use_dynamic_session_regime: *use_dynamic_session_regime,
                    },
                    same_kernel_helpers::str_pair_refs(leg_settlement_currencies),
                    fx_quote,
                )? {
                    *yielded += 1;
                    return Ok(Some(bf));
                }
            },
        }
    }
}

/// Chronological multi-symbol portfolio replay sharing one Lighter L1 quota and/or gross cap.
fn prepare_portfolio_streams(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: Vec<Vec<BasisReplayFrame>>,
) -> Result<(Vec<BasisReplayConfig>, Vec<BasisTapeStream>)> {
    manifest.validate()?;
    ensure!(
        manifest.entries.len() == configs.len() && configs.len() == streams.len(),
        "portfolio manifest entries, configs, and frame streams must have matching lengths"
    );
    let mut effective_configs = Vec::with_capacity(configs.len());
    for (entry, base_cfg) in manifest.entries.iter().zip(configs.iter()) {
        let mut cfg = base_cfg.clone();
        entry.apply_overrides(&mut cfg)?;
        effective_configs.push(cfg);
    }
    let iters: Vec<BasisTapeStream> = streams
        .into_iter()
        .enumerate()
        .map(|(i, frames)| {
            ensure!(
                !frames.is_empty(),
                "portfolio symbol '{}' stream must not be empty",
                manifest.entries[i].symbol
            );
            Ok(BasisTapeStream::VecFrames {
                frames: frames.into_iter(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((effective_configs, iters))
}

pub fn run_portfolio_basis_replay(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: Vec<Vec<BasisReplayFrame>>,
) -> Result<PortfolioBasisReplayReport> {
    let (effective_configs, mut iters) = prepare_portfolio_streams(manifest, configs, streams)?;
    run_portfolio_with_streams(manifest, &effective_configs, &mut iters)
}

fn run_portfolio_with_streams(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: &mut [BasisTapeStream],
) -> Result<PortfolioBasisReplayReport> {
    portfolio::run::<ReplaySession>(manifest, configs, streams)
}

fn resolve_manifest_path(base_dir: Option<&Path>, raw: &Path) -> PathBuf {
    if raw.is_absolute() || raw.exists() {
        return raw.to_path_buf();
    }
    if let Some(dir) = base_dir {
        let joined = dir.join(raw);
        if joined.exists() {
            return joined;
        }
    }
    raw.to_path_buf()
}

fn load_portfolio_manifest_inputs(
    manifest_path: &Path,
) -> Result<(
    PortfolioReplayManifest,
    Vec<BasisReplayConfig>,
    Vec<BasisTapeStream>,
)> {
    ensure!(
        manifest_path.is_file(),
        "portfolio manifest '{}' does not exist or is not a file",
        manifest_path.display()
    );
    let raw_manifest = fs::read_to_string(manifest_path)
        .with_context(|| format!("read portfolio manifest '{}'", manifest_path.display()))?;
    let manifest: PortfolioReplayManifest =
        serde_json::from_str(&raw_manifest).with_context(|| {
            format!(
                "parse PortfolioReplayManifest '{}'",
                manifest_path.display()
            )
        })?;
    manifest.validate()?;
    let base_dir = manifest_path.parent();

    let mut configs = Vec::with_capacity(manifest.entries.len());
    let mut streams = Vec::with_capacity(manifest.entries.len());
    for entry in &manifest.entries {
        let cfg_path = resolve_manifest_path(base_dir, &entry.config_path);
        ensure!(
            cfg_path.is_file(),
            "config file '{}' for symbol '{}' does not exist",
            cfg_path.display(),
            entry.symbol
        );
        let raw_cfg = fs::read_to_string(&cfg_path)
            .with_context(|| format!("read basis config '{}'", cfg_path.display()))?;
        let mut cfg: BasisReplayConfig = serde_json::from_str(&raw_cfg)
            .with_context(|| format!("parse BasisReplayConfig '{}'", cfg_path.display()))?;
        entry.apply_overrides(&mut cfg)?;
        let tape_path = resolve_manifest_path(base_dir, &entry.tape_path);
        let fallback_ccy =
            same_kernel_helpers::settlement_currencies_from_venue_pair(&entry.venue_pair);
        let stream = BasisTapeStream::open(&tape_path, &cfg, fallback_ccy)?;
        configs.push(cfg);
        streams.push(stream);
    }

    Ok((manifest, configs, streams))
}

fn run_portfolio_manifest_inner(
    manifest_path: &Path,
    legacy: bool,
) -> Result<(PortfolioBasisReplayReport, Option<u64>)> {
    let (manifest, configs, mut streams) = load_portfolio_manifest_inputs(manifest_path)?;
    let use_same_kernel = !legacy
        && configs.iter().all(|cfg| {
            cfg.execution_latency.execution_mode == ReplayExecutionMode::SequentialBounded
        });
    if !legacy && !use_same_kernel {
        let has_seq = configs.iter().any(|cfg| {
            cfg.execution_latency.execution_mode == ReplayExecutionMode::SequentialBounded
        });
        ensure!(
            !has_seq,
            "mixed execution_mode portfolio manifests cannot fall back to legacy Simultaneous replay; align all entries to SequentialBounded or pass --legacy-replay"
        );
    }
    let rep = if use_same_kernel {
        same_kernel_portfolio::run_same_kernel_portfolio_with_streams(
            &manifest,
            &configs,
            &mut streams,
        )?
    } else {
        run_portfolio_with_streams(&manifest, &configs, &mut streams)?
    };
    Ok((rep, manifest.min_m_cum_trials))
}

/// Offline CLI loader and evaluator for `cross_venue basis-portfolio-replay <MANIFEST>`.
/// A portfolio shares one quota scheduler, so every symbol must support the same kernel.
pub fn run_portfolio_basis_manifest_file(
    manifest_path: &Path,
) -> Result<PortfolioBasisReplayReport> {
    Ok(run_portfolio_manifest_inner(manifest_path, false)?.0)
}

/// Legacy portfolio replay loader & evaluator behind
/// `cross_venue basis-portfolio-replay --legacy-replay <MANIFEST>`.
pub fn run_portfolio_basis_manifest_file_legacy(
    manifest_path: &Path,
) -> Result<PortfolioBasisReplayReport> {
    Ok(run_portfolio_manifest_inner(manifest_path, true)?.0)
}

/// Paired synthetic diagnostic comparing classic hedge-leg fallback vs `PreferReduceOnlySurvivingLeg`
/// ADL protection & mandatory reference-oracle entry gating.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasisBenchmarkReport {
    pub disclaimer: String,
    pub classic_hedge_arm: BasisReplayReport,
    pub adl_shielded_arm: BasisReplayReport,
}

fn dec_s(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap_or(Decimal::ONE)
}

/// Deterministic offline benchmark for `cross_venue basis-bench`.
pub fn run_basis_benchmark() -> Result<BasisBenchmarkReport> {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000_000,
        eval_start_ms: 1_002_000,
        eval_end_ms: 1_020_000,
        drain_end_ms: 1_025_000,
    };

    let mut frames = Vec::new();
    for step in 0..=25_u64 {
        let now_ms = 1_000_000 + step * 1_000;
        let (p_bid, p_ask, h_bid, h_ask, oracle, adl_shock) = if (3..=5).contains(&step) {
            // Valid +18 bp entry dislocation aligned with oracle.
            ("99.90", "99.92", "100.10", "100.12", "100.00", None)
        } else if step == 7 {
            // Sudden 40% ADL cut on the profitable short Hedge leg!
            (
                "100.00",
                "100.02",
                "100.00",
                "100.02",
                "100.00",
                Some(AdlShockEvent {
                    leg: PairedLeg::Hedge,
                    cut_fraction: 0.40,
                }),
            )
        } else if (11..=13).contains(&step) {
            // Dislocated oracle trap (+45 bp oracle skew while spread looks attractive).
            ("99.90", "99.92", "100.12", "100.14", "100.45", None)
        } else if step >= 15 {
            // Exit spread convergence.
            ("100.05", "100.07", "99.99", "100.01", "100.03", None)
        } else {
            ("99.99", "100.01", "99.99", "100.01", "100.00", None)
        };

        frames.push(BasisReplayFrame {
            now_ms,
            primary: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s(p_bid),
                dec_s("20"),
                dec_s(p_ask),
                dec_s("20"),
            )?,
            hedge: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s(h_bid),
                dec_s("20"),
                dec_s(h_ask),
                dec_s("20"),
            )?,
            reference_oracle_px: Some(dec_s(oracle)),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        });
    }

    let base_core = BasisCoreConfig {
        primary_venue_id: "venue_a".into(),
        hedge_venue_id: "venue_b".into(),
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 35.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 200.0,
        max_notional_usd: 400.0,
        max_order_usd: 250.0,
        max_total_notional_usd: 400.0,
        ladder_floor_frac: 0.25,
        ladder_scale_bps: 2.0,
        ladder_convex_power: 1.0,
        max_hold_ms: 3_600_000,
        max_primary_book_age_ms: 250,
        max_hedge_book_age_ms: 2_000,
        max_venue_clock_skew_ms: 2_000,
        slippage_bps: 8.0,
        max_oracle_divergence_bps: 25.0,
        require_reference_oracle_for_entry: true,
        residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
        adl_delta_breaker: AdlDeltaBreakerConfig::default(),
        kalman_basis: None,
        funding_settlement: Default::default(),
        multi_oracle: None,
        latency_budget: Default::default(),
        spread_cost_entry_coeff: 0.0,
        primary_entry_fee_bps: 0.0,
        primary_exit_fee_bps: 0.0,
        hedge_entry_fee_bps: 0.0,
        hedge_exit_fee_bps: 0.0,
        fee_rebate_bps: 0.0,
        take_fraction: 0.5,
        session_bands: None,
        toxicity_guard: Default::default(),
    };
    let constraints = BasisLegConstraints {
        primary_step_size: dec_s("0.01"),
        primary_min_order_size: dec_s("0.01"),
        primary_min_order_notional_usd: 5.0,
        hedge_step_size: dec_s("0.01"),
        hedge_min_order_size: dec_s("0.01"),
        hedge_min_order_notional_usd: 10.0,
        ..Default::default()
    };

    let mut classic_core = base_core.clone();
    classic_core.residual_policy = ResidualRecoveryPolicy::PreferHedgeVenue;
    classic_core.max_oracle_divergence_bps = 100.0;
    classic_core.require_reference_oracle_for_entry = false;

    let classic_cfg = BasisReplayConfig {
        core: classic_core,
        constraints,
        window,
        initial_capital_usd: 1_000.0,
        daily_loss_limit_pct: 0.05,
        primary_taker_fee_bps: 2.0,
        hedge_taker_fee_bps: 2.0,
        primary_maker_fee_bps: None,
        tape_session_regime: default_tape_session_regime(),
        use_dynamic_session_regime: false,
        execution_latency: Default::default(),
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    };
    let shielded_cfg = BasisReplayConfig {
        core: base_core,
        ..classic_cfg.clone()
    };

    let classic_hedge_arm = run_continuous_basis_replay(&classic_cfg, &frames)?;
    let adl_shielded_arm = run_continuous_basis_replay(&shielded_cfg, &frames)?;

    Ok(BasisBenchmarkReport {
        disclaimer: "synthetic_diagnostic_not_10h_oos_evidence".into(),
        classic_hedge_arm,
        adl_shielded_arm,
    })
}

/// Side-by-side summary of one Track 02 same-event parity scenario comparing the live
/// `SequentialBasisEngine` against [`run_continuous_basis_replay`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track02ParityScenarioResult {
    pub scenario_id: String,
    pub passed: bool,
    pub mismatch_reasons: Vec<String>,
    pub replay_entries_filled: u64,
    pub live_entries_filled: u64,
    pub replay_exits_filled: u64,
    pub live_exits_filled: u64,
    pub replay_rate_limit_blocked_entries: u64,
    pub live_rate_limit_blocked_entries: u64,
    pub replay_single_leg_orphans: u64,
    pub live_orphan_events: u64,
    pub replay_orphan_unwind_fills: u64,
    pub live_orphan_unwind_fills: u64,
    pub replay_terminal_inv_primary: f64,
    pub live_terminal_inv_entropy: f64,
    pub replay_terminal_inv_hedge: f64,
    pub live_terminal_inv_lighter: f64,
}

/// Aggregate deterministic Track 02 same-event parity report emitted by `cross_venue track02-parity`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track02ParityReport {
    pub schema: String,
    pub all_passed: bool,
    pub scenarios_total: usize,
    pub scenarios_passed: usize,
    pub scenarios: Vec<Track02ParityScenarioResult>,
}

fn build_sequential_config_for_parity(
    cfg: &BasisReplayConfig,
) -> crate::strategy::sequential_basis::EntropyLighterConfig {
    use crate::strategy::sequential_basis::{
        EntropyLighterConfig, LighterBudgetConfig, SequentialExecutionMode, SequentialLeg,
        SequentialOrphanUnwindConfig, SessionBandParams, SessionBandsConfig,
    };

    let eff = effective_core_with_roundtrip_fee_gate(cfg);
    let mut sq = EntropyLighterConfig {
        network: "mainnet".to_owned(),
        hl_dex: "io".to_owned(),
        hl_coin: "io:PARITY".to_owned(),
        lighter_market_id: 0,
        lighter_symbol: "PARITY".to_owned(),
        execution_mode: SequentialExecutionMode::SequentialBounded,
        first_leg: match cfg.execution_latency.sequential_first_leg {
            PairedLeg::Primary => SequentialLeg::Entropy,
            PairedLeg::Hedge => SequentialLeg::Lighter,
        },
        dynamic_leg_switching: false,
        enforce_roundtrip_fee_gate: true,
        entropy_entry_fee_bps: eff.primary_entry_fee_bps,
        entropy_exit_fee_bps: eff.primary_exit_fee_bps,
        lighter_entry_fee_bps: eff.hedge_entry_fee_bps,
        lighter_exit_fee_bps: eff.hedge_exit_fee_bps,
        entropy_maker_fee_bps: cfg.primary_maker_fee_bps,
        fee_rebate_bps: eff.fee_rebate_bps,
        entry_bp: cfg.core.entry_bp,
        exit_bp: cfg.core.exit_bp,
        max_entry_bp: cfg.core.max_entry_bp,
        persist_ms: cfg.core.persist_ms,
        post_trade_refresh_lock: cfg.core.post_trade_refresh_lock,
        clip_usd: cfg.core.clip_usd,
        max_notional_usd: cfg.core.max_notional_usd,
        canary_max_order_usd: cfg.core.max_order_usd,
        canary_max_total_notional_usd: cfg.core.max_total_notional_usd.max(cfg.core.max_order_usd),
        max_worst_case_residual_notional_usd: cfg
            .execution_latency
            .max_worst_case_residual_notional_usd
            .unwrap_or(5_000.0)
            .clamp(1.0, 5_000.0),
        allocated_capital_usd: cfg.initial_capital_usd,
        daily_loss_limit_pct: cfg.daily_loss_limit_pct,
        ladder_floor_frac: cfg.core.ladder_floor_frac,
        ladder_scale_bps: cfg.core.ladder_scale_bps,
        ladder_convex_power: cfg.core.ladder_convex_power,
        max_hold_ms: cfg.core.max_hold_ms,
        max_entropy_book_age_ms: cfg.core.max_primary_book_age_ms,
        max_lighter_book_age_ms: cfg.core.max_hedge_book_age_ms,
        max_venue_clock_skew_ms: cfg.core.max_venue_clock_skew_ms,
        slippage_bps: cfg.core.slippage_bps,
        take_fraction: cfg.core.take_fraction,
        max_oracle_divergence_bps: cfg.core.max_oracle_divergence_bps,
        require_reference_oracle_for_entry: cfg.core.require_reference_oracle_for_entry,
        residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
        adl_delta_breaker: cfg.core.adl_delta_breaker,
        kalman_basis: cfg.core.kalman_basis,
        funding_settlement: cfg.core.funding_settlement,
        multi_oracle: cfg.core.multi_oracle,
        latency_budget: cfg.core.latency_budget,
        spread_cost_entry_coeff: cfg.core.spread_cost_entry_coeff,
        slow_band_enabled: cfg.slow_band.is_some(),
        slow_band: cfg.slow_band.clone().unwrap_or_default(),
        toxicity_guard: cfg.core.toxicity_guard,
        track02_extensions: cfg.track02_extensions,
        orphan_unwind: SequentialOrphanUnwindConfig::from_replay_params(
            cfg.execution_latency.orphan_unwind.unwind_delay_ms,
            cfg.execution_latency.orphan_unwind.max_hold_ms,
            cfg.execution_latency.orphan_unwind.protective_limit_bps,
            cfg.execution_latency.orphan_unwind.max_retries,
        ),
        ..EntropyLighterConfig::default()
    };

    if let Some(sb) = &cfg.core.session_bands {
        sq.session_bands = SessionBandsConfig {
            enabled: sb.enabled,
            us_rth: SessionBandParams {
                entry_bp: sb.us_rth.entry_bp,
                exit_bp: sb.us_rth.exit_bp,
                max_entry_bp: sb.us_rth.max_entry_bp,
                slippage_bps: sb.us_rth.slippage_bps,
                persist_ms: sb.us_rth.persist_ms,
            },
            non_rth: SessionBandParams {
                entry_bp: sb.non_rth.entry_bp,
                exit_bp: sb.non_rth.exit_bp,
                max_entry_bp: sb.non_rth.max_entry_bp,
                slippage_bps: sb.non_rth.slippage_bps,
                persist_ms: sb.non_rth.persist_ms,
            },
        };
    } else {
        sq.session_bands.enabled = false;
    }

    sq.entropy_budget.enforced = false;

    let hedge_budget_cfg = cfg.execution_latency.hedge_order_budget.or_else(|| {
        cfg.execution_latency
            .order_budget
            .map(ReplayLegBudgetConfig::SlidingWindow)
    });
    match hedge_budget_cfg {
        Some(ReplayLegBudgetConfig::LighterStandard(lb))
            if lb.window_ms == LighterStandardBudget::WINDOW_MS
                && lb.max_creates_per_window == LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN
                && lb.max_cancels_per_window == LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN
                && lb.max_rest_per_window == LighterStandardBudget::HARD_CAP_PER_MIN =>
        {
            sq.lighter_budget = LighterBudgetConfig {
                soft_entry_cap_rest: ((lb.max_rest_per_window * u32::from(lb.entry_soft_cap_pct))
                    / 100)
                    .clamp(1, LighterStandardBudget::REST_HARD_CAP_PER_MIN),
                tx_type_soft_entry_cap: ((lb.max_creates_per_window
                    * u32::from(lb.entry_soft_cap_pct))
                    / 100)
                    .clamp(1, LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN),
                cooldown_ms_on_rate_limit: lb
                    .cooldown_ms_on_rate_limit
                    .max(LighterStandardBudget::MIN_COOLDOWN_MS),
                max_consecutive_rate_limits_before_halt: lb.max_consecutive_rate_limits_before_halt,
                shared_quota_dir: None,
                enforced: true,
            };
        }
        Some(ReplayLegBudgetConfig::LighterStandard(_))
        | Some(ReplayLegBudgetConfig::SlidingWindow(_))
        | None => {
            sq.lighter_budget.enforced = false;
        }
    }
    sq
}

struct AdlLegState<'a> {
    inv_primary: &'a mut Decimal,
    primary_cost: &'a mut Decimal,
    inv_hedge: &'a mut Decimal,
    hedge_cost: &'a mut Decimal,
    ledger: &'a mut ReplayCashLedger,
    primary_settle_scale: Decimal,
}

fn apply_adl_shock_on_legs(
    frame: &BasisReplayFrame,
    idx: usize,
    constraints: &BasisLegConstraints,
    dust: Decimal,
    st: &mut AdlLegState<'_>,
) -> Result<bool> {
    let Some(shock) = frame.adl_shock else {
        return Ok(false);
    };
    ensure!(
        shock.cut_fraction.is_finite() && shock.cut_fraction > 0.0 && shock.cut_fraction <= 1.0,
        "frame {idx}: ADL cut_fraction must be in (0, 1]"
    );
    let frac = decimal_from_f64(shock.cut_fraction).context("non-finite ADL cut_fraction")?;
    let (pos, cost, step, book, scale) = match shock.leg {
        PairedLeg::Primary => (
            &mut *st.inv_primary,
            &mut *st.primary_cost,
            constraints.primary_step_size,
            &frame.primary,
            st.primary_settle_scale,
        ),
        PairedLeg::Hedge => (
            &mut *st.inv_hedge,
            &mut *st.hedge_cost,
            constraints.hedge_step_size,
            &frame.hedge,
            Decimal::ONE,
        ),
    };
    if pos.abs() > dust {
        let cut = quantize_step_qty(pos.abs() * frac, step)?.min(pos.abs());
        if cut > Decimal::ZERO {
            fill_leg_at_touch(
                pos,
                cost,
                st.ledger,
                LegTouchFill {
                    leg: shock.leg,
                    is_buy: *pos < Decimal::ZERO,
                    qty: cut,
                    exec_px: (book.bid_px + book.ask_px) * Decimal::new(5, 1) * scale,
                    fee_bps: 0.0,
                    count_traded_notional: false,
                },
            )?;
        }
    }
    Ok(true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SameKernelOrderKind {
    Leg1 { is_entry: bool },
    Leg2 { is_entry: bool, is_exit: bool },
    OrphanUnwind,
    EmergencyReduce { reduce_only: bool },
    Flatten { count_as_drain: bool },
}

struct SameKernelSubmitReq {
    kind: SameKernelOrderKind,
    leg: crate::strategy::sequential_basis::SequentialLeg,
    client_id: String,
    is_buy: bool,
    qty: Decimal,
    limit_price: Decimal,
    time_in_force: aleph_exec::OmsTimeInForce,
    reduce_only: bool,
}

struct SameKernelPendingOrder {
    kind: SameKernelOrderKind,
    leg: crate::strategy::sequential_basis::SequentialLeg,
    client_id: String,
    gw_order_id: String,
    exec_at_ms: u64,
    is_buy: bool,
    qty: Decimal,
    limit_price: Decimal,
    time_in_force: aleph_exec::OmsTimeInForce,
    reduce_only: bool,
}

#[derive(Default)]
struct SameKernelStats {
    frame_count: usize,
    prev_ms: u64,
    warmup_ticks: u64,
    eval_ticks: u64,
    drain_ticks: u64,
    first_eval_ms: Option<u64>,
    prev_eval_ms: Option<u64>,
    last_eval_ms: Option<u64>,
    max_eval_gap_ms: u64,
    peak_gross_notional_usd: f64,
    residual_since_ms: Option<u64>,
    max_unplanned_residual_ms: u64,
    entries_filled: u64,
    exits_filled: u64,
    primary_adl_reduce_only_fills: u64,
    hedge_residual_fills: u64,
    non_reduce_only_residual_orders: u64,
    adl_halt_count: u64,
    oracle_blocked_ticks: u64,
    rate_limit_blocked_entries: u64,
    rate_limit_already_blocked_tick: bool,
    portfolio_notional_blocked_entries: u64,
    latency_blocked_entries: u64,
    delayed_order_misses: u64,
    orphan_unwind_fills: u64,
    orphan_unwind_pnl_usd: f64,
    orphan_detected_ms: Option<u64>,
    orphan_max_hold_ms: u64,
    cancel_in_flight_toxic_fills: u64,
    drain_flatten_fills: u64,
    needs_reconcile: bool,
    resting_leg1: Vec<same_kernel_passive::RestingLeg1>,
    passive_leg1: Option<same_kernel_passive::PassiveLeg1Attribution>,
    last_valid_fx_scales: Option<crate::strategy::pair_basis::FxScaleTriple>,
    current_eval_fx_scales: Option<crate::strategy::pair_basis::FxScaleTriple>,
    leg1_eval_fx_scales: Option<crate::strategy::pair_basis::FxScaleTriple>,
    current_valuation_fx_scales: Option<crate::strategy::pair_basis::FxScaleTriple>,
    current_fx_entry_blocked: bool,
    current_fx_voluntary_exit_blocked: bool,
    fx_blocked_entries: u64,
}

#[path = "basis_replay_decision_clock.rs"]
mod decision_clock;
#[path = "basis_replay_same_kernel.rs"]
mod same_kernel;
#[path = "basis_replay_cycles.rs"]
mod same_kernel_cycles;
#[path = "basis_replay_same_kernel_episodes.rs"]
mod same_kernel_episodes;
#[path = "basis_replay_same_kernel_orders.rs"]
mod same_kernel_orders;
use same_kernel_orders::effective_core_with_roundtrip_fee_gate;
#[path = "basis_replay_portfolio.rs"]
mod portfolio;
#[path = "basis_replay_venue_alloc.rs"]
mod venue_alloc;
#[path = "basis_replay_venue_caps.rs"]
mod venue_caps;
pub use venue_caps::{ReplayPortfolioVenueCapsConfig, ReplayVenueRiskCap};
#[path = "basis_replay_flat_ranking.rs"]
mod flat_ranking;
pub use flat_ranking::ReplayFlatRankingMode;
#[path = "basis_replay_same_kernel_helpers.rs"]
mod same_kernel_helpers;
#[path = "basis_replay_same_kernel_passive.rs"]
mod same_kernel_passive;
#[path = "basis_replay_same_kernel_portfolio.rs"]
mod same_kernel_portfolio;
pub use same_kernel::run_same_kernel_basis_replay;
pub use same_kernel_passive::PassiveLeg1Attribution;
pub use same_kernel_portfolio::run_same_kernel_portfolio_basis_replay;

/// Read `ALEPH_MCUM_TRIALS` from the process environment when set to a valid `u64`.
#[must_use]
pub fn read_mcum_trials_env() -> Option<u64> {
    std::env::var("ALEPH_MCUM_TRIALS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

/// Attach `"m_cum_trials_applied": n` to a serialized JSON object report when `m_cum` is `Some(n)`.
///
/// Leaves the JSON value completely unchanged when `m_cum` is `None`.
#[must_use]
pub fn attach_mcum_trials_json(
    mut value: serde_json::Value,
    m_cum: Option<u64>,
) -> serde_json::Value {
    if let Some(n) = m_cum
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert("m_cum_trials_applied".to_owned(), serde_json::json!(n));
    }
    value
}

/// Execute `cross_venue basis-replay [--legacy-replay] CONFIG TAPE` and apply `ALEPH_MCUM_TRIALS`.
pub fn run_basis_replay_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    let (legacy, cfg, tape) = match args_ref.as_slice() {
        [c, t] => (false, *c, *t),
        ["--legacy-replay", c, t] | [c, t, "--legacy-replay"] => (true, *c, *t),
        _ => anyhow::bail!("Usage: cross_venue basis-replay [--legacy-replay] CONFIG TAPE"),
    };
    let rep = if legacy {
        run_basis_tape_file_legacy(Path::new(cfg), Path::new(tape))?
    } else {
        run_basis_tape_file(Path::new(cfg), Path::new(tape))?
    };
    Ok(attach_mcum_trials_json(
        serde_json::to_value(&rep)?,
        read_mcum_trials_env(),
    ))
}

/// Execute `cross_venue basis-portfolio-replay [--legacy-replay] MANIFEST` and apply `ALEPH_MCUM_TRIALS`.
fn effective_mcum_trials(env: Option<u64>, manifest_min: Option<u64>) -> Option<u64> {
    env.into_iter().chain(manifest_min).max()
}

pub fn run_portfolio_replay_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    let (legacy, manifest) = match args_ref.as_slice() {
        [m] => (false, *m),
        ["--legacy-replay", m] | [m, "--legacy-replay"] => (true, *m),
        _ => {
            anyhow::bail!("Usage: cross_venue basis-portfolio-replay [--legacy-replay] MANIFEST")
        }
    };
    let (rep, manifest_min_mcum) = run_portfolio_manifest_inner(Path::new(manifest), legacy)?;
    Ok(attach_mcum_trials_json(
        serde_json::to_value(&rep)?,
        effective_mcum_trials(read_mcum_trials_env(), manifest_min_mcum),
    ))
}

fn drive_sequential_engine_parity(
    scenario_id: &str,
    cfg: &BasisReplayConfig,
    frames: &[BasisReplayFrame],
) -> Result<Track02ParityScenarioResult> {
    let replay_rep = run_continuous_basis_replay(cfg, frames)?;
    let same_rep = run_same_kernel_basis_replay(cfg, frames)?;

    let mut mismatch_reasons = Vec::new();
    if replay_rep.entries_filled != same_rep.entries_filled {
        mismatch_reasons.push(format!(
            "entries_filled mismatch: replay={} live={}",
            replay_rep.entries_filled, same_rep.entries_filled
        ));
    }
    if replay_rep.exits_filled != same_rep.exits_filled {
        mismatch_reasons.push(format!(
            "exits_filled mismatch: replay={} live={}",
            replay_rep.exits_filled, same_rep.exits_filled
        ));
    }
    if replay_rep.rate_limit_blocked_entries != same_rep.rate_limit_blocked_entries {
        mismatch_reasons.push(format!(
            "rate_limit_blocked_entries mismatch: replay={} live={}",
            replay_rep.rate_limit_blocked_entries, same_rep.rate_limit_blocked_entries
        ));
    }
    if replay_rep.single_leg_orphans != same_rep.single_leg_orphans {
        mismatch_reasons.push(format!(
            "orphan_events mismatch: replay={} live={}",
            replay_rep.single_leg_orphans, same_rep.single_leg_orphans
        ));
    }
    if replay_rep.orphan_unwind_fills != same_rep.orphan_unwind_fills {
        mismatch_reasons.push(format!(
            "orphan_unwind_fills mismatch: replay={} live={}",
            replay_rep.orphan_unwind_fills, same_rep.orphan_unwind_fills
        ));
    }
    if (replay_rep.terminal_inv_primary - same_rep.terminal_inv_primary).abs() > 1e-6 {
        mismatch_reasons.push(format!(
            "terminal_inv_primary mismatch: replay={} live={}",
            replay_rep.terminal_inv_primary, same_rep.terminal_inv_primary
        ));
    }
    if (replay_rep.terminal_inv_hedge - same_rep.terminal_inv_hedge).abs() > 1e-6 {
        mismatch_reasons.push(format!(
            "terminal_inv_hedge mismatch: replay={} live={}",
            replay_rep.terminal_inv_hedge, same_rep.terminal_inv_hedge
        ));
    }
    if (replay_rep.net_cash_usd - same_rep.net_cash_usd).abs() > 1e-6 {
        mismatch_reasons.push(format!(
            "net_cash_usd mismatch: replay={} live={}",
            replay_rep.net_cash_usd, same_rep.net_cash_usd
        ));
    }

    Ok(Track02ParityScenarioResult {
        scenario_id: scenario_id.to_owned(),
        passed: mismatch_reasons.is_empty(),
        mismatch_reasons,
        replay_entries_filled: replay_rep.entries_filled,
        live_entries_filled: same_rep.entries_filled,
        replay_exits_filled: replay_rep.exits_filled,
        live_exits_filled: same_rep.exits_filled,
        replay_rate_limit_blocked_entries: replay_rep.rate_limit_blocked_entries,
        live_rate_limit_blocked_entries: same_rep.rate_limit_blocked_entries,
        replay_single_leg_orphans: replay_rep.single_leg_orphans,
        live_orphan_events: same_rep.single_leg_orphans,
        replay_orphan_unwind_fills: replay_rep.orphan_unwind_fills,
        live_orphan_unwind_fills: same_rep.orphan_unwind_fills,
        replay_terminal_inv_primary: replay_rep.terminal_inv_primary,
        live_terminal_inv_entropy: same_rep.terminal_inv_primary,
        replay_terminal_inv_hedge: replay_rep.terminal_inv_hedge,
        live_terminal_inv_lighter: same_rep.terminal_inv_hedge,
    })
}

fn parity_frame(
    now_ms: u64,
    p_bid: &str,
    p_ask: &str,
    h_bid: &str,
    h_ask: &str,
) -> Result<BasisReplayFrame> {
    Ok(BasisReplayFrame {
        now_ms,
        primary: NormalizedLegBook::from_l1(
            now_ms,
            now_ms,
            p_bid.parse()?,
            Decimal::new(10, 0),
            p_ask.parse()?,
            Decimal::new(10, 0),
        )?,
        hedge: NormalizedLegBook::from_l1(
            now_ms,
            now_ms,
            h_bid.parse()?,
            Decimal::new(10, 0),
            h_ask.parse()?,
            Decimal::new(10, 0),
        )?,
        reference_oracle_px: Some("100.00".parse()?),
        regime: session_regime_at(now_ms),
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    })
}

fn parity_base_config(start_ms: u64, end_ms: u64) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 40.0,
            persist_ms: 0,
            post_trade_refresh_lock: true,
            clip_usd: 50.0,
            max_notional_usd: 100.0,
            max_order_usd: 50.0,
            max_total_notional_usd: 100.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 8.0,
            max_oracle_divergence_bps: 50.0,
            require_reference_oracle_for_entry: false,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement: Default::default(),
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.90,
            primary_exit_fee_bps: 0.90,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: 1.0,
            session_bands: None,
            toxicity_guard: Default::default(),
        },
        constraints: BasisLegConstraints::default(),
        window: ReplayWindowSpec {
            warmup_start_ms: start_ms,
            eval_start_ms: start_ms,
            eval_end_ms: end_ms,
            drain_end_ms: end_ms,
        },
        initial_capital_usd: 500.0,
        daily_loss_limit_pct: 0.05,
        primary_taker_fee_bps: 0.90,
        hedge_taker_fee_bps: 0.0,
        primary_maker_fee_bps: None,
        tape_session_regime: SessionRegime::OffHours,
        use_dynamic_session_regime: true,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            enforce_roundtrip_fee_gate: true,
            ..ReplayExecutionLatencyConfig::default()
        },
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

/// Run the 4 deterministic Track 02 same-event parity checks comparing
/// [`SequentialBasisEngine`] and [`run_continuous_basis_replay`].
pub fn run_track02_same_event_parity() -> Result<Track02ParityReport> {
    use crate::strategy::basis_core::{BasisSessionBandParams, BasisSessionBandsConfig};

    // Scenario 1: Persist timer + roundtrip entry/exit fill parity.
    let mut cfg1 = parity_base_config(1_000, 5_000);
    cfg1.core.persist_ms = 100;
    let frames1 = vec![
        parity_frame(1_000, "99.99", "100.00", "100.15", "100.16")?, // starts persist timer
        parity_frame(1_100, "99.99", "100.00", "100.15", "100.16")?, // persists -> entry
        parity_frame(2_500, "100.10", "100.12", "100.04", "100.06")?, // closes roundtrip
    ];
    let s1 = drive_sequential_engine_parity("persist_entry_and_exit_roundtrip", &cfg1, &frames1)?;

    // Scenario 2: Session bands (US_RTH 5bp vs Non-RTH 12bp) under identical 9bp spread.
    let mut off_hours_ts = 1_700_000_000_000u64;
    while session_regime_at(off_hours_ts) != SessionRegime::OffHours {
        off_hours_ts += 3_600_000;
    }
    let mut us_rth_ts = off_hours_ts + 3_600_000;
    while session_regime_at(us_rth_ts) != SessionRegime::UsRth {
        us_rth_ts += 3_600_000;
    }
    let mut cfg2 = parity_base_config(off_hours_ts, us_rth_ts + 10_000);
    cfg2.core.session_bands = Some(BasisSessionBandsConfig {
        enabled: true,
        us_rth: BasisSessionBandParams {
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            slippage_bps: 8.0,
            persist_ms: None,
        },
        non_rth: BasisSessionBandParams {
            entry_bp: 12.0,
            exit_bp: 0.0,
            max_entry_bp: 40.0,
            slippage_bps: 10.0,
            persist_ms: None,
        },
    });
    let frames2 = vec![
        parity_frame(off_hours_ts, "99.99", "100.00", "100.09", "100.10")?, // 9bp < 13.8bp Non-RTH -> blocked
        parity_frame(us_rth_ts, "99.99", "100.00", "100.09", "100.10")?, // 9bp >= 6.8bp US_RTH -> enters
        parity_frame(us_rth_ts + 2_000, "100.10", "100.12", "100.04", "100.06")?, // closes
    ];
    let s2 = drive_sequential_engine_parity(
        "session_bands_us_rth_vs_off_hours_gating",
        &cfg2,
        &frames2,
    )?;

    // Scenario 3: HTTP 429 cooldown blocks new entry while keeping reduce-only exit exempt.
    let mut cfg3 = parity_base_config(2_000, 10_000);
    cfg3.execution_latency.hedge_order_budget = Some(ReplayLegBudgetConfig::LighterStandard(
        LighterStandardLegBudgetConfig {
            window_ms: 60_000,
            max_creates_per_window: 40,
            max_cancels_per_window: 40,
            max_rest_per_window: 60,
            entry_soft_cap_pct: 100,
            cooldown_ms_on_rate_limit: 60_000,
            max_consecutive_rate_limits_before_halt: 3,
        },
    ));
    cfg3.execution_latency.synthetic_rate_limit_bursts = vec![SyntheticRateLimitBurst {
        trigger_at_ms: 3_000,
        leg: PairedLeg::Hedge,
        retry_after_ms: None,
    }];
    let frames3 = vec![
        parity_frame(2_000, "99.99", "100.00", "100.15", "100.16")?, // enters $50 before 429
        parity_frame(3_100, "99.99", "100.00", "100.15", "100.16")?, // second $50 entry blocked by 429 cooldown
        parity_frame(5_000, "100.10", "100.12", "100.04", "100.06")?, // exempt exit allowed during 429 cooldown
    ];
    let s3 = drive_sequential_engine_parity(
        "rate_limit_cooldown_entry_block_exit_allow",
        &cfg3,
        &frames3,
    )?;

    // Scenario 4: Bounded orphan unwind after Leg 2 miss flattens Leg 1 symmetrically.
    let mut cfg4 = parity_base_config(1_000, 10_000);
    cfg4.execution_latency.primary_order_delay_ms = 0;
    cfg4.execution_latency.hedge_order_delay_ms = 50;
    cfg4.execution_latency.orphan_unwind = OrphanUnwindConfig {
        enabled: true,
        unwind_delay_ms: 10,
        protective_limit_bps: 20.0,
        max_retries: 3,
        retry_interval_ms: 10,
        max_hold_ms: 1_000,
    };
    let frames4 = vec![
        parity_frame(2_000, "99.98", "100.00", "100.12", "100.14")?, // Primary fills 100.00, Leg 2 queued 2050
        parity_frame(2_050, "99.98", "100.00", "99.50", "99.52")?,   // Leg 2 misses -> arms orphan
        parity_frame(2_060, "99.98", "100.00", "99.50", "99.52")?, // >= 10ms -> bounded unwind flattens Primary
    ];
    let s4 = drive_sequential_engine_parity("orphan_unwind_bounded_recovery", &cfg4, &frames4)?;

    let scenarios = vec![s1, s2, s3, s4];
    let scenarios_passed = scenarios.iter().filter(|s| s.passed).count();
    let scenarios_total = scenarios.len();
    let all_passed = scenarios_passed == scenarios_total;
    Ok(Track02ParityReport {
        schema: "alephtx_track02_same_event_parity_v1".to_owned(),
        all_passed,
        scenarios_total,
        scenarios_passed,
        scenarios,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_basis_core(
        clip_usd: f64,
        max_notional_usd: f64,
        max_order_usd: f64,
    ) -> BasisCoreConfig {
        BasisCoreConfig {
            primary_venue_id: "a".into(),
            hedge_venue_id: "b".into(),
            entry_bp: 10.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd,
            max_notional_usd,
            max_order_usd,
            max_total_notional_usd: max_notional_usd,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 2.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 3_600_000,
            max_primary_book_age_ms: 250,
            max_hedge_book_age_ms: 2_000,
            max_venue_clock_skew_ms: 2_000,
            slippage_bps: 8.0,
            max_oracle_divergence_bps: 25.0,
            require_reference_oracle_for_entry: true,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement: Default::default(),
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.0,
            primary_exit_fee_bps: 0.0,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: 0.5,
            session_bands: None,
            toxicity_guard: Default::default(),
        }
    }

    #[test]
    fn basis_benchmark_uses_surviving_leg_reduce_only_and_blocks_oracle_trap() {
        let report = run_basis_benchmark().unwrap();
        assert!(!report.adl_shielded_arm.is_full_10h_continuous);
        assert_eq!(report.adl_shielded_arm.non_reduce_only_residual_orders, 0);
        assert!(report.adl_shielded_arm.primary_adl_reduce_only_fills > 0);
        assert!(report.adl_shielded_arm.oracle_blocked_ticks > 0);
        assert!(report.classic_hedge_arm.non_reduce_only_residual_orders > 0);
    }

    #[test]
    fn basis_replay_enforces_694_ten_hour_continuous_coverage_and_fail_closed_inputs() {
        let cfg = BasisReplayConfig {
            core: test_basis_core(50.0, 100.0, 100.0),
            constraints: BasisLegConstraints::default(),
            window: ReplayWindowSpec {
                warmup_start_ms: 1_000,
                eval_start_ms: 2_000,
                eval_end_ms: 2_000 + FULL_10H_CONTINUOUS_MS,
                drain_end_ms: 2_000 + FULL_10H_CONTINUOUS_MS,
            },
            initial_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            primary_taker_fee_bps: 2.0,
            hedge_taker_fee_bps: 2.0,
            primary_maker_fee_bps: None,
            tape_session_regime: SessionRegime::OffHours,
            use_dynamic_session_regime: false,
            execution_latency: Default::default(),
            track02_extensions: None,
            slow_band: None,
            cross_stablecoin_fx: None,
        };
        let make_frame = |now_ms: u64, adl_shock: Option<AdlShockEvent>| BasisReplayFrame {
            now_ms,
            primary: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s("100.0"),
                dec_s("5"),
                dec_s("100.1"),
                dec_s("5"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s("100.0"),
                dec_s("5"),
                dec_s("100.1"),
                dec_s("5"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.05")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        };

        // Gapped endpoints spanning 10h MUST report `is_full_10h_continuous == false`.
        let gapped = vec![
            make_frame(2_000, None),
            make_frame(2_000 + FULL_10H_CONTINUOUS_MS, None),
        ];
        let rep_gapped = run_continuous_basis_replay(&cfg, &gapped).unwrap();
        assert!(!rep_gapped.is_full_10h_continuous);

        // Dense 60s cadence across full 10h reports `is_full_10h_continuous == true`.
        let dense: Vec<BasisReplayFrame> = (0..=600_u64)
            .map(|i| make_frame(2_000 + i * 60_000, None))
            .collect();
        let rep_dense = run_continuous_basis_replay(&cfg, &dense).unwrap();
        assert!(rep_dense.is_full_10h_continuous);

        // Regressed clock and invalid ADL cut_fraction fail closed.
        assert!(
            run_continuous_basis_replay(&cfg, &[make_frame(3_000, None), make_frame(2_500, None)])
                .is_err()
        );
        assert!(
            run_continuous_basis_replay(
                &cfg,
                &[make_frame(
                    2_500,
                    Some(AdlShockEvent {
                        leg: PairedLeg::Hedge,
                        cut_fraction: 1.5,
                    }),
                )]
            )
            .is_err()
        );
    }

    #[test]
    fn basis_replay_blocks_warmup_entries_enforces_reduce_only_direction_and_respects_regime() {
        let cfg = BasisReplayConfig {
            core: test_basis_core(200.0, 400.0, 250.0),
            constraints: BasisLegConstraints {
                primary_step_size: dec_s("0.01"),
                primary_min_order_size: dec_s("0.01"),
                primary_min_order_notional_usd: 5.0,
                hedge_step_size: dec_s("0.01"),
                hedge_min_order_size: dec_s("0.01"),
                hedge_min_order_notional_usd: 10.0,
                ..Default::default()
            },
            window: ReplayWindowSpec {
                warmup_start_ms: 1_000,
                eval_start_ms: 2_000,
                eval_end_ms: 10_000,
                drain_end_ms: 12_000,
            },
            initial_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            primary_taker_fee_bps: 2.0,
            hedge_taker_fee_bps: 2.0,
            primary_maker_fee_bps: None,
            tape_session_regime: SessionRegime::OffHours,
            use_dynamic_session_regime: false,
            execution_latency: Default::default(),
            track02_extensions: None,
            slow_band: None,
            cross_stablecoin_fx: None,
        };

        // Strong >10 bp dislocation inside warmup window (now_ms < eval_start_ms) must NOT open.
        let warmup_frame = BasisReplayFrame {
            now_ms: 1_500,
            primary: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                dec_s("99.90"),
                dec_s("20"),
                dec_s("99.92"),
                dec_s("20"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                dec_s("100.10"),
                dec_s("20"),
                dec_s("100.12"),
                dec_s("20"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.00")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        };
        let rep = run_continuous_basis_replay(&cfg, &[warmup_frame]).unwrap();
        assert_eq!(rep.warmup_ticks, 1);
        assert_eq!(rep.eval_ticks, 0);
        assert_eq!(rep.entries_filled, 0);
        assert_eq!(rep.fees_usd, 0.0);
        assert_eq!(rep.terminal_inv_primary, 0.0);
        assert_eq!(rep.terminal_inv_hedge, 0.0);

        // Reduce-only direction helper never allows same-sign expansion or flat increase.
        assert_eq!(reducible_qty(Decimal::ZERO, true), Decimal::ZERO);
        assert_eq!(reducible_qty(Decimal::ZERO, false), Decimal::ZERO);
        assert_eq!(reducible_qty(dec_s("2"), true), Decimal::ZERO);
        assert_eq!(reducible_qty(dec_s("-2"), false), Decimal::ZERO);
        assert_eq!(reducible_qty(dec_s("2"), false), dec_s("2"));
        assert_eq!(reducible_qty(dec_s("-2"), true), dec_s("2"));

        // Crossed/non-positive books fail closed.
        let crossed = BasisReplayFrame {
            now_ms: 2_500,
            primary: NormalizedLegBook {
                source_ms: 2_500,
                receipt_ms: 2_500,
                bid_px: dec_s("100.20"),
                bid_sz: dec_s("5"),
                ask_px: dec_s("100.10"),
                ask_sz: dec_s("5"),
                bids: vec![(dec_s("100.20"), dec_s("5"))],
                asks: vec![(dec_s("100.10"), dec_s("5"))],
            },
            hedge: NormalizedLegBook::from_l1(
                2_500,
                2_500,
                dec_s("100.00"),
                dec_s("5"),
                dec_s("100.10"),
                dec_s("5"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.05")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        };
        assert!(run_continuous_basis_replay(&cfg, &[crossed]).is_err());

        // Tape conversion respects caller-provided regime instead of fabricating UsRth.
        let perp_frames =
            load_perp_frames_from_path(Path::new("examples/crypto_funding_paper.json")).unwrap();
        let converted = basis_frames_from_perp_frames(
            &perp_frames,
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        assert!(
            converted
                .iter()
                .all(|f| f.regime == SessionRegime::OffHours)
        );
        // Causal funding_clock + leg oracle fallback extracted safely from PerpFrame fixture.
        assert!(converted.iter().any(|f| f.funding_clock.is_some()));
        assert!(converted.iter().all(|f| f.reference_oracle_px.is_some()));
    }

    #[test]
    fn basis_frames_isolates_asynchronous_dual_leg_funding_clocks() {
        use crate::strategy::relative_value::{FundingForecast, FundingPoint};

        let perp_frames =
            load_perp_frames_from_path(Path::new("examples/crypto_funding_paper.json")).unwrap();
        let mut frame = perp_frames
            .into_iter()
            .find(|f| {
                basis_frames_from_perp_frames(
                    std::slice::from_ref(f),
                    0,
                    Decimal::ONE,
                    Decimal::ONE,
                    SessionRegime::OffHours,
                )
                .is_ok()
            })
            .unwrap();
        let now = frame.now_ms;
        let pt = |at_ms: u64, rate_bps: i64| FundingPoint {
            at_ms,
            rate: Decimal::new(rate_bps, 4),
            uncertainty_bps: Decimal::ZERO,
            oracle_price: Decimal::ONE,
        };
        let fc = |payments: Vec<FundingPoint>| FundingForecast {
            observed_at_ms: now,
            payments,
        };

        // 1. Primary settles earlier (at now + 1_000, paying +3 bp) while hedge settles later
        // (at now + 60_000, receiving +5 bp): at primary's settlement, hedge cashflow MUST be 0.0!
        frame.legs[0].forecast = Some(fc(vec![
            pt(now + 120_000, 8),
            pt(now - 1, 9),
            pt(now + 1_000, 3),
        ]));
        frame.legs[1].forecast = Some(fc(vec![pt(now + 60_000, 5)]));
        let converted = basis_frames_from_perp_frames(
            std::slice::from_ref(&frame),
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        let clock1 = converted[0].funding_clock.unwrap();
        assert_eq!(clock1.next_settlement_ms, now + 1_000);
        assert!((clock1.primary_funding_bps_per_period - 3.0).abs() < 1e-9);
        assert!(clock1.hedge_funding_bps_per_period.abs() < 1e-12);

        // Verify BasisCoreEngine computes -3.0 bp carry (blocks adverse entry inside blackout)
        // rather than +2.0 bp (which would have falsely allowed entry!).
        let mut core_cfg = test_basis_core(100.0, 500.0, 250.0);
        core_cfg.max_primary_book_age_ms = 10_000;
        core_cfg.max_hedge_book_age_ms = 10_000;
        core_cfg.max_oracle_divergence_bps = 50.0;
        core_cfg.require_reference_oracle_for_entry = false;
        core_cfg.funding_settlement = crate::strategy::basis_core::FundingSettlementConfig {
            enabled: true,
            pre_settlement_blackout_ms: 5_000,
            adverse_funding_block_bps: 0.5,
            funding_exit_weight: 1.0,
            max_exit_bp_adjust: 10.0,
            ..Default::default()
        };
        let mut engine = BasisCoreEngine::new(core_cfg, BasisLegConstraints::default()).unwrap();
        let dl = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_from_ms(now)).unwrap();
        let p_book = NormalizedLegBook::from_l1(
            now,
            now,
            dec_s("99.90"),
            dec_s("10"),
            dec_s("99.92"),
            dec_s("10"),
        )
        .unwrap();
        let h_book = NormalizedLegBook::from_l1(
            now,
            now,
            dec_s("100.10"),
            dec_s("10"),
            dec_s("100.12"),
            dec_s("10"),
        )
        .unwrap();
        let act = engine.on_books_with_context(
            crate::strategy::basis_core::BasisCoreBooksInput {
                now_ms: now,
                primary: &p_book,
                hedge: &h_book,
                daily_loss: &dl,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::OffHours,
            },
            BasisMarketContext {
                funding_clock: Some(clock1),
                ..BasisMarketContext::default()
            },
        );
        assert_eq!(
            act,
            BasisCoreAction::Hold {
                reason: "funding_blackout_adverse_carry"
            }
        );

        // 2. Hedge settles at `now` while primary is later -> primary cashflow MUST be 0.0.
        frame.legs[1].forecast = Some(fc(vec![pt(now, 5), pt(now + 60_000, 2)]));
        let c2 = basis_frames_from_perp_frames(
            std::slice::from_ref(&frame),
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        let clock2 = c2[0].funding_clock.unwrap();
        assert_eq!(clock2.next_settlement_ms, now);
        assert!(clock2.primary_funding_bps_per_period.abs() < 1e-12);
        assert!((clock2.hedge_funding_bps_per_period - 5.0).abs() < 1e-9);

        // 3. Synchronized settlement (`at_ms == now + 1_000` on both) preserves both cashflows.
        frame.legs[1].forecast = Some(fc(vec![pt(now + 1_000, 5)]));
        let c3 = basis_frames_from_perp_frames(
            std::slice::from_ref(&frame),
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        let clock3 = c3[0].funding_clock.unwrap();
        assert_eq!(clock3.next_settlement_ms, now + 1_000);
        assert!((clock3.primary_funding_bps_per_period - 3.0).abs() < 1e-9);
        assert!((clock3.hedge_funding_bps_per_period - 5.0).abs() < 1e-9);

        // 4. Future forecast timestamp fails closed to None.
        let mut future = frame;
        future.legs[1].forecast.as_mut().unwrap().observed_at_ms = now + 1;
        let c4 = basis_frames_from_perp_frames(
            &[future],
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        assert!(c4[0].funding_clock.is_none());

        // 5. Verify P0 normalized metrics in BasisReplayReport on benchmark.
        let bench = run_basis_benchmark().unwrap();
        assert!(bench.adl_shielded_arm.traded_notional_usd > 0.0);
        assert_eq!(
            bench.adl_shielded_arm.net_per_roundtrip_usd,
            Some(bench.adl_shielded_arm.net_cash_usd / bench.adl_shielded_arm.exits_filled as f64)
        );
        assert_eq!(
            bench.adl_shielded_arm.net_to_fee_ratio,
            Some(bench.adl_shielded_arm.net_cash_usd / bench.adl_shielded_arm.fees_usd)
        );
        assert_eq!(
            bench.adl_shielded_arm.net_per_notional_bps,
            Some(
                (bench.adl_shielded_arm.net_cash_usd / bench.adl_shielded_arm.traded_notional_usd)
                    * 10_000.0
            )
        );
    }

    #[test]
    fn basis_replay_prices_multi_level_ioc_fills_at_l2_vwap_not_l1_touch() {
        let mut core = test_basis_core(110.0, 120.0, 120.0);
        // Full 1.0 multi-level exit VWAP is 100.05 vs 100.20 (-14.97 bp); authorize it explicitly
        // so M10 decision-time L2 voluntary-exit clipping lets the full 1.0 sweep exercise VWAP fill pricing.
        core.exit_bp = -20.0;
        core.max_entry_bp = 50.0;
        core.ladder_scale_bps = 0.0;
        core.slippage_bps = 50.0;
        core.take_fraction = 1.0;
        let cfg = BasisReplayConfig {
            core,
            constraints: BasisLegConstraints::default(),
            window: ReplayWindowSpec {
                warmup_start_ms: 1_000,
                eval_start_ms: 2_000,
                eval_end_ms: 4_000,
                drain_end_ms: 5_000,
            },
            initial_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            primary_taker_fee_bps: 0.0,
            hedge_taker_fee_bps: 0.0,
            primary_maker_fee_bps: None,
            tape_session_regime: SessionRegime::OffHours,
            use_dynamic_session_regime: false,
            execution_latency: Default::default(),
            track02_extensions: None,
            slow_band: None,
            cross_stablecoin_fx: None,
        };

        // Entry frame (t=2_000): primary L1=100.00 (0.4), L2=100.05 (0.6, +14.99 bp >= 10 bp) => 1.0 VWAP = 100.03.
        // Hedge L1 bid=100.20 (5.0). L1-priced replay would record entry at 100.00; L2 VWAP records 100.03.
        let mut p_entry = NormalizedLegBook::from_l1(
            2_000,
            2_000,
            dec_s("99.90"),
            dec_s("5"),
            dec_s("100.00"),
            dec_s("0.4"),
        )
        .unwrap();
        p_entry.asks = vec![
            (dec_s("100.00"), dec_s("0.4")),
            (dec_s("100.05"), dec_s("0.6")),
        ];
        let h_entry = NormalizedLegBook::from_l1(
            2_000,
            2_000,
            dec_s("100.20"),
            dec_s("5"),
            dec_s("100.22"),
            dec_s("5"),
        )
        .unwrap();

        // Exit frame (t=3_000): primary L1=100.20 (0.25), L2=100.00 (0.75) => 1.0 VWAP = 100.05.
        // Hedge L1 ask=100.20 (5.0). Net PnL = (100.05 - 100.03) + (100.20 - 100.20) = +0.02 USD
        // (whereas buggy L1-touch pricing would claim +0.20 USD).
        let mut p_exit = NormalizedLegBook::from_l1(
            3_000,
            3_000,
            dec_s("100.20"),
            dec_s("0.25"),
            dec_s("100.22"),
            dec_s("5"),
        )
        .unwrap();
        p_exit.bids = vec![
            (dec_s("100.20"), dec_s("0.25")),
            (dec_s("100.00"), dec_s("0.75")),
        ];
        let h_exit = NormalizedLegBook::from_l1(
            3_000,
            3_000,
            dec_s("100.18"),
            dec_s("5"),
            dec_s("100.20"),
            dec_s("5"),
        )
        .unwrap();

        let frames = vec![
            BasisReplayFrame {
                now_ms: 2_000,
                primary: p_entry,
                hedge: h_entry,
                reference_oracle_px: Some(dec_s("100.10")),
                regime: SessionRegime::OffHours,
                primary_lease_ok: true,
                adl_shock: None,
                funding_clock: None,
                hedge_rtt_ms: None,
                realized_vol_bps_per_sqrt_s: None,
                leg_settlements: Default::default(),
                fx_quote: None,
            },
            BasisReplayFrame {
                now_ms: 3_000,
                primary: p_exit,
                hedge: h_exit,
                reference_oracle_px: Some(dec_s("100.20")),
                regime: SessionRegime::OffHours,
                primary_lease_ok: true,
                adl_shock: None,
                funding_clock: None,
                hedge_rtt_ms: None,
                realized_vol_bps_per_sqrt_s: None,
                leg_settlements: Default::default(),
                fx_quote: None,
            },
        ];

        let report = run_continuous_basis_replay(&cfg, &frames).unwrap();
        assert_eq!(report.entries_filled, 1);
        assert_eq!(report.exits_filled, 1);
        assert!(report.terminal_inv_primary.abs() <= 1e-12);
        assert!(report.terminal_inv_hedge.abs() <= 1e-12);
        // Primary buy 100.03 + Hedge sell 100.20 + Primary sell 100.05 + Hedge buy 100.20 = 400.48.
        assert!((report.traded_notional_usd - 400.48).abs() <= 1e-9);
        assert!((report.realized_pnl_usd - 0.02).abs() <= 1e-9);
        assert!((report.net_cash_usd - 0.02).abs() <= 1e-9);
    }

    fn latency_test_base_config() -> BasisReplayConfig {
        let mut core = test_basis_core(100.0, 100.0, 100.0);
        core.primary_venue_id = "arcus".into();
        core.hedge_venue_id = "lighter".into();
        core.max_entry_bp = 40.0;
        core.ladder_scale_bps = 0.0;
        core.max_primary_book_age_ms = 5_000;
        core.max_hedge_book_age_ms = 5_000;
        core.max_venue_clock_skew_ms = 5_000;
        core.max_oracle_divergence_bps = 50.0;
        core.require_reference_oracle_for_entry = false;
        core.residual_policy = ResidualRecoveryPolicy::PreferHedgeVenue;
        core.take_fraction = 1.0;
        BasisReplayConfig {
            core,
            constraints: BasisLegConstraints::default(),
            window: ReplayWindowSpec {
                warmup_start_ms: 1_000,
                eval_start_ms: 2_000,
                eval_end_ms: 10_000,
                drain_end_ms: 12_000,
            },
            initial_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            primary_taker_fee_bps: 0.0,
            hedge_taker_fee_bps: 0.0,
            primary_maker_fee_bps: None,
            tape_session_regime: SessionRegime::OffHours,
            use_dynamic_session_regime: false,
            execution_latency: ReplayExecutionLatencyConfig::default(),
            track02_extensions: None,
            slow_band: None,
            cross_stablecoin_fx: None,
        }
    }

    fn mk_frame(
        now_ms: u64,
        p_bid: &str,
        p_ask: &str,
        h_bid: &str,
        h_ask: &str,
        hedge_rtt_ms: Option<f64>,
    ) -> BasisReplayFrame {
        BasisReplayFrame {
            now_ms,
            primary: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s(p_bid),
                dec_s("10"),
                dec_s(p_ask),
                dec_s("10"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s(h_bid),
                dec_s("10"),
                dec_s(h_ask),
                dec_s("10"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.00")),
            regime: SessionRegime::OffHours,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        }
    }

    #[test]
    fn basis_replay_300ms_taker_delay_executes_on_delayed_book_and_records_miss() {
        // At t=2000, +20bp dislocation (Arcus ask 99.90, Lighter bid 100.12).
        // By t=2300 (300ms Lighter speed-bump arrival), Lighter bid has fallen to 99.95
        // (below hedge_limit_px ~100.04) -> delayed hedge misses, whereas 0ms fills cleanly!
        let frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_100, "99.98", "100.00", "99.95", "99.97", None),
            mk_frame(2_300, "99.98", "100.00", "99.95", "99.97", None),
            mk_frame(2_600, "99.98", "100.00", "99.95", "99.97", None),
        ];

        let zero_delay = run_continuous_basis_replay(&latency_test_base_config(), &frames).unwrap();
        assert_eq!(zero_delay.entries_filled, 1);
        assert_eq!(zero_delay.delayed_order_misses, 0);
        assert_eq!(zero_delay.hedge_residual_fills, 0);

        let mut cfg_300 = latency_test_base_config();
        cfg_300.execution_latency.hedge_order_delay_ms = 300;
        let delayed = run_continuous_basis_replay(&cfg_300, &frames).unwrap();
        assert_eq!(delayed.entries_filled, 1);
        assert!(delayed.delayed_order_misses >= 1);
        assert!(delayed.hedge_residual_fills >= 1);
        assert!(delayed.max_unplanned_residual_ms >= 300);
        assert!(delayed.net_cash_usd < zero_delay.net_cash_usd);
    }

    #[test]
    fn basis_replay_cancel_cooldown_and_latency_budget_block_entries_while_exits_stay_open() {
        // Cycle 1: enter at t=2000, exit at t=2100.
        // Cycle 2: dislocation reappears at t=2200 (only 100ms after t=2100 exit) -> blocked by 300ms cancel cooldown!
        // Dislocation persists at t=2500 (400ms after t=2100) -> allowed!
        let frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", Some(50.0)),
            mk_frame(2_100, "100.05", "100.07", "99.95", "99.97", Some(50.0)),
            mk_frame(2_200, "99.88", "99.90", "100.12", "100.14", Some(50.0)),
            mk_frame(2_500, "99.88", "99.90", "100.12", "100.14", Some(50.0)),
            mk_frame(2_900, "100.05", "100.07", "99.95", "99.97", Some(50.0)),
        ];

        let no_cd = run_continuous_basis_replay(&latency_test_base_config(), &frames).unwrap();
        assert_eq!(no_cd.entries_filled, 2);
        assert_eq!(no_cd.exits_filled, 2);
        assert_eq!(no_cd.latency_blocked_entries, 0);

        let mut cfg_cd = latency_test_base_config();
        cfg_cd.execution_latency.cancel_delay_ms = 300;
        let with_cd = run_continuous_basis_replay(&cfg_cd, &frames).unwrap();
        assert_eq!(with_cd.entries_filled, 2);
        assert_eq!(with_cd.exits_filled, 2);
        assert_eq!(with_cd.latency_blocked_entries, 1);

        // LatencyBudgetConfig (max_entry_rtt_ms=250): entry blocked at 300ms RTT, but existing position still exits!
        let mut cfg_lb = latency_test_base_config();
        cfg_lb.core.latency_budget.enabled = true;
        cfg_lb.core.latency_budget.max_entry_rtt_ms = 250.0;
        let lb_frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", Some(50.0)),
            mk_frame(2_100, "100.05", "100.07", "99.95", "99.97", Some(300.0)),
            mk_frame(2_200, "99.88", "99.90", "100.12", "100.14", Some(300.0)),
        ];
        let lb_rep = run_continuous_basis_replay(&cfg_lb, &lb_frames).unwrap();
        assert_eq!(lb_rep.entries_filled, 1);
        assert_eq!(lb_rep.exits_filled, 1);
        assert!(lb_rep.terminal_inv_primary.abs() <= 1e-12);
    }

    #[test]
    fn basis_replay_order_budget_blocks_entries_at_soft_cap_while_exits_stay_exempt() {
        // Soft cap = floor(4 * 50%) = 2 dispatches per 60s window.
        // Entry 1 (t=2000, weight=1), Exit 1 (t=2100, weight=2 -> reaches soft cap 2).
        // Entry 2 (t=2200) must be blocked by rate-limit soft cap; Entry 1 still exited cleanly!
        let frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_100, "100.05", "100.07", "99.95", "99.97", None),
            mk_frame(2_200, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(63_000, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(63_100, "100.05", "100.07", "99.95", "99.97", None),
        ];

        let mut cfg = latency_test_base_config();
        cfg.window.eval_end_ms = 65_000;
        cfg.window.drain_end_ms = 66_000;
        cfg.execution_latency.order_budget = Some(OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 4,
            entry_soft_cap_pct: 50,
            cooldown_ms_on_rate_limit: 15_000,
            max_consecutive_rate_limits_before_halt: 5,
        });

        let rep = run_continuous_basis_replay(&cfg, &frames).unwrap();
        assert_eq!(rep.rate_limit_blocked_entries, 1);
        // After the 60s window slides past t=2100 (at t=63000), Cycle 2 enters and exits cleanly!
        assert_eq!(rep.entries_filled, 2);
        assert_eq!(rep.exits_filled, 2);
        assert!(rep.terminal_inv_primary.abs() <= 1e-12);
    }

    #[test]
    fn sequential_bounded_avoids_miss_orphan_and_enforces_roundtrip_fee_gate() {
        // Warmup t=1950 shows +24bp dislocation (Primary ask 99.90, Hedge bid 100.14).
        // With 50ms primary feed delay, at t=2000 engine still sees t=1950's Primary 99.90
        // and emits EnterPairIoc, but real t=2000 Primary ask has jumped to 100.10 (misses!).
        // Simultaneous dispatches Hedge anyway -> 1-leg orphan!
        // SequentialBounded dispatches static Primary leg FIRST -> misses -> skips Hedge!
        let frames = vec![
            mk_frame(1_950, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_000, "100.08", "100.10", "100.12", "100.14", None),
            mk_frame(2_100, "100.08", "100.10", "100.08", "100.10", None),
        ];

        let mut sim_cfg = latency_test_base_config();
        sim_cfg.execution_latency.primary_feed_delay_ms = 50;
        sim_cfg.execution_latency.primary_order_delay_ms = 50;
        sim_cfg.execution_latency.hedge_order_delay_ms = 0;
        sim_cfg.execution_latency.orphan_unwind.enabled = true;
        let sim_rep = run_continuous_basis_replay(&sim_cfg, &frames).unwrap();
        assert_eq!(sim_rep.single_leg_orphans, 1);
        assert_eq!(sim_rep.entries_filled, 0);

        let mut seq_cfg = sim_cfg.clone();
        seq_cfg.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
        seq_cfg.execution_latency.sequential_first_leg = PairedLeg::Primary;
        let seq_rep = run_continuous_basis_replay(&seq_cfg, &frames).unwrap();
        assert_eq!(seq_rep.single_leg_orphans, 0);
        assert_eq!(seq_rep.entries_filled, 0);
        assert!(seq_rep.terminal_inv_primary.abs() <= 1e-12);
        assert!(seq_rep.terminal_inv_hedge.abs() <= 1e-12);

        // Mandatory 4-leg roundtrip_fee gate: 2 * (2.0 + 2.0) = 8.0 bps on top of entry_bp = 10.0 bps.
        // At +15 bp raw edge (99.90 vs 100.05), gate=false enters; gate=true blocks.
        // At +22 bp raw edge (99.90 vs 100.12), gate=true enters cleanly.
        let fee_frames_15bp = vec![
            mk_frame(2_000, "99.88", "99.90", "100.05", "100.07", None),
            mk_frame(2_100, "100.05", "100.07", "99.95", "99.97", None),
        ];
        let mut fee_cfg = latency_test_base_config();
        fee_cfg.primary_taker_fee_bps = 2.0;
        fee_cfg.hedge_taker_fee_bps = 2.0;
        fee_cfg.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;

        let unblocked = run_continuous_basis_replay(&fee_cfg, &fee_frames_15bp).unwrap();
        assert_eq!(unblocked.entries_filled, 1);

        fee_cfg.execution_latency.enforce_roundtrip_fee_gate = true;
        let blocked = run_continuous_basis_replay(&fee_cfg, &fee_frames_15bp).unwrap();
        assert_eq!(blocked.entries_filled, 0);

        let fee_frames_22bp = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_100, "100.05", "100.07", "99.95", "99.97", None),
        ];
        let cleared = run_continuous_basis_replay(&fee_cfg, &fee_frames_22bp).unwrap();
        assert_eq!(cleared.entries_filled, 1);
    }

    #[test]
    fn book_depletion_state_consumes_unchanged_bands_and_resets_on_refresh() {
        // Direct unit check on BookDepletionState: unchanged L1/L2 keeps consumed depth;
        // refreshed size on L1 resets L1 while unchanged L2 stays partially depleted.
        let mut dep = BookDepletionState::default();
        let mut b1 = NormalizedLegBook::from_l1(
            2_000,
            2_000,
            dec_s("99.88"),
            dec_s("5"),
            dec_s("100.00"),
            dec_s("0.4"),
        )
        .unwrap();
        b1.asks = vec![
            (dec_s("100.00"), dec_s("0.4")),
            (dec_s("100.05"), dec_s("0.6")),
        ];
        dep.primary.sync_book(&b1);
        dep.record_fill(PairedLeg::Primary, &b1, true, dec_s("0.6"));

        let mat_same = dep.materialized_book(PairedLeg::Primary, &b1, false);
        assert_eq!(mat_same.asks, vec![(dec_s("100.05"), dec_s("0.4"))]);

        let mut b2 = b1.clone();
        b2.source_ms = 2_100;
        b2.receipt_ms = 2_100;
        b2.asks = vec![
            (dec_s("100.00"), dec_s("0.5")),
            (dec_s("100.05"), dec_s("0.6")),
        ];
        let mat_refreshed = dep.materialized_book(PairedLeg::Primary, &b2, false);
        assert_eq!(
            mat_refreshed.asks,
            vec![
                (dec_s("100.00"), dec_s("0.5")),
                (dec_s("100.05"), dec_s("0.4")),
            ]
        );

        // Full replay check: unchanged (99.90, 1.0) ask across t=2000, 2100, 2200 fills only ONCE
        // (1.0 qty), never infinitely refilling, then refills at t=2300 when size refreshes to 1.2!
        let mk_thin = |now_ms: u64, ask_sz: &str| BasisReplayFrame {
            now_ms,
            primary: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s("99.88"),
                dec_s("10"),
                dec_s("99.90"),
                dec_s(ask_sz),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s("100.12"),
                dec_s("10"),
                dec_s("100.14"),
                dec_s("10"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.00")),
            regime: SessionRegime::OffHours,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        };
        let frames = vec![
            mk_thin(2_000, "1.0"),
            mk_thin(2_100, "1.0"),
            mk_thin(2_200, "1.0"),
            mk_thin(2_300, "1.2"),
        ];
        let mut cfg = latency_test_base_config();
        cfg.core.clip_usd = 100.0;
        cfg.core.max_notional_usd = 400.0;
        cfg.core.max_order_usd = 400.0;
        cfg.core.max_total_notional_usd = 400.0;

        let rep = run_continuous_basis_replay(&cfg, &frames).unwrap();
        assert_eq!(rep.entries_filled, 2);
        // clip_usd=100 / h_bound=100.12 floors to 0.99 per fill -> 2 * 0.99 = 1.98 (unchanged ticks at t=2100/2200 do NOT refill).
        assert!((rep.terminal_inv_primary - 1.98).abs() <= 1e-9);
    }

    #[test]
    fn feed_delay_and_cancel_in_flight_toxic_fill() {
        // Warmup t=1950 shows Primary ask 99.90 (seen at t=2000 under 50ms feed delay).
        // At t=2000 real Primary ask jumped to 100.05 -> order misses and enters PendingCancel
        // over [2000, 2200). At t=2100 Primary ask drops to 99.94 <= limit -> toxic fill!
        let frames_toxic = vec![
            mk_frame(1_950, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_000, "100.03", "100.05", "100.12", "100.14", None),
            mk_frame(2_100, "99.92", "99.94", "100.00", "100.02", None),
        ];
        let mut cfg = latency_test_base_config();
        // Resting/cancel-in-flight modeling applies to Simultaneous limit orders; SequentialBounded
        // uses single-shot IOC (tested in basis_replay_causality_tests).
        cfg.execution_latency.execution_mode = ReplayExecutionMode::Simultaneous;
        cfg.execution_latency.primary_feed_delay_ms = 50;
        cfg.execution_latency.cancel_delay_ms = 200;
        cfg.execution_latency.orphan_unwind.enabled = true;

        let rep_toxic = run_continuous_basis_replay(&cfg, &frames_toxic).unwrap();
        assert_eq!(rep_toxic.cancel_in_flight_toxic_fills, 1);
        assert_eq!(rep_toxic.single_leg_orphans, 1);

        // If the opposing cross happens at t=2200 (>= cancel_sent_ms + cancel_delay_ms),
        // the cancel already landed cleanly -> zero toxic fills!
        let frames_clean = vec![
            mk_frame(1_950, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_000, "100.03", "100.05", "100.12", "100.14", None),
            mk_frame(2_200, "99.92", "99.94", "100.00", "100.02", None),
        ];
        let rep_clean = run_continuous_basis_replay(&cfg, &frames_clean).unwrap();
        assert_eq!(rep_clean.cancel_in_flight_toxic_fills, 0);
        assert_eq!(rep_clean.single_leg_orphans, 0);
    }

    #[test]
    fn asymmetric_lighter_standard_40_40_60_per_leg_quota_throttle() {
        // Primary unlimited; Hedge uses Lighter Standard (40 Create/60s, 40 Cancel/60s, 60 REST/60s).
        // 22 entry+exit cycles inside 60s -> first 20 cycles consume 40 creates (20 entry + 20 exit);
        // 21st and 22nd entries are blocked by Hedge's 40/60s quota, while exits remain exempt!
        let mut frames = Vec::new();
        for i in 0..22_u64 {
            let t_ent = 2_000 + i * 200;
            let t_ext = t_ent + 100;
            frames.push(mk_frame(t_ent, "99.88", "99.90", "100.12", "100.14", None));
            frames.push(mk_frame(t_ext, "100.05", "100.07", "99.95", "99.97", None));
        }

        let mut cfg = latency_test_base_config();
        cfg.window.eval_end_ms = 20_000;
        cfg.window.drain_end_ms = 21_000;
        cfg.execution_latency.primary_order_budget = None;
        cfg.execution_latency.hedge_order_budget = Some(ReplayLegBudgetConfig::LighterStandard(
            LighterStandardLegBudgetConfig::default(),
        ));

        let rep = run_continuous_basis_replay(&cfg, &frames).unwrap();
        assert_eq!(rep.entries_filled, 20);
        assert_eq!(rep.exits_filled, 20);
        assert_eq!(rep.rate_limit_blocked_entries, 2);
        assert!(rep.terminal_inv_primary.abs() <= 1e-12);
        assert!(rep.terminal_inv_hedge.abs() <= 1e-12);

        // Also verify 60 REST/60s shared ceiling when cancels consume REST units on Hedge:
        // 25 missed Hedge entries with cancel_delay_ms=1 -> 25 creates + 25 cancels = 50 REST,
        // leaving only 10 REST (< 15 remaining creates) before 60 REST/60s blocks!
        let mut rest_frames = Vec::new();
        for i in 0..25_u64 {
            let t = 2_000 + i * 10;
            // Hedge bid at 100.12 vs Primary ask 99.90 triggers entry, but Hedge delay=5ms hits
            // missed frame at t+5 where Hedge bid dropped to 99.95 -> creates PendingCancel!
            rest_frames.push(mk_frame(t, "99.88", "99.90", "100.12", "100.14", None));
            rest_frames.push(mk_frame(t + 5, "99.88", "99.90", "99.95", "99.97", None));
        }
        // Wait for last cancel ack, then send 8 successful entry+exit pairs (16 creates + 16 REST):
        // 50 + 10 = 60 REST -> at most 5 pairs (10 creates/REST) can succeed before 60 REST/60s!
        for j in 0..8_u64 {
            let t_ent = 3_000 + j * 200;
            let t_ext = t_ent + 100;
            rest_frames.push(mk_frame(t_ent, "99.88", "99.90", "100.12", "100.14", None));
            rest_frames.push(mk_frame(t_ext, "100.05", "100.07", "99.95", "99.97", None));
        }
        let mut rest_cfg = latency_test_base_config();
        rest_cfg.window.eval_end_ms = 20_000;
        rest_cfg.window.drain_end_ms = 21_000;
        rest_cfg.execution_latency.hedge_order_delay_ms = 5;
        rest_cfg.execution_latency.cancel_delay_ms = 2;
        rest_cfg.execution_latency.orphan_unwind.enabled = true;
        rest_cfg.execution_latency.orphan_unwind.unwind_delay_ms = 1;
        rest_cfg.execution_latency.hedge_order_budget = Some(
            ReplayLegBudgetConfig::LighterStandard(LighterStandardLegBudgetConfig::default()),
        );
        // Set Primary order_delay = 5 too and make Primary miss at t+5 so no Primary orphans occur:
        rest_cfg.execution_latency.primary_order_delay_ms = 5;
        let rest_frames_clean: Vec<BasisReplayFrame> = rest_frames
            .into_iter()
            .map(|mut f| {
                if f.now_ms < 2_500 && (f.now_ms - 2_000) % 10 == 5 {
                    f.primary = NormalizedLegBook::from_l1(
                        f.now_ms,
                        f.now_ms,
                        dec_s("100.08"),
                        dec_s("10"),
                        dec_s("100.10"),
                        dec_s("10"),
                    )
                    .unwrap();
                }
                f
            })
            .collect();
        let rest_rep = run_continuous_basis_replay(&rest_cfg, &rest_frames_clean).unwrap();
        assert!(rest_rep.rate_limit_blocked_entries >= 3);
        assert!(rest_rep.entries_filled <= 5);
    }

    #[test]
    fn orphan_bounded_unwind_and_one_leg_entries_filled_fix() {
        // At t=2000, Primary (0ms) fills +1.0 at 99.90; Hedge (100ms) misses at t=2100.
        // Without orphan_unwind (PreferReduceOnlySurvivingLeg): entries_filled MUST be 0 (not 1!).
        // With orphan_unwind (100ms delay, 8bp limit): unwinds Primary at t=2200 (bid 99.85, -5bp),
        // recording single_leg_orphans=1, orphan_unwind_fills=1, orphan_max_hold_ms>=100,
        // orphan_unwind_pnl_usd = -0.05, and entries_filled=0!
        let frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_100, "99.85", "99.87", "99.95", "99.97", None),
            mk_frame(2_200, "99.85", "99.87", "99.95", "99.97", None),
        ];

        let mut no_uw = latency_test_base_config();
        no_uw.core.residual_policy = ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg;
        no_uw.execution_latency.hedge_order_delay_ms = 100;
        let rep_no_uw = run_continuous_basis_replay(&no_uw, &frames).unwrap();
        assert_eq!(rep_no_uw.entries_filled, 0);
        assert_eq!(rep_no_uw.single_leg_orphans, 1);

        let mut with_uw = no_uw.clone();
        with_uw.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
        with_uw.execution_latency.orphan_unwind = OrphanUnwindConfig {
            enabled: true,
            unwind_delay_ms: 100,
            protective_limit_bps: 8.0,
            max_retries: 2,
            retry_interval_ms: 100,
            max_hold_ms: 500,
        };
        let rep_uw = run_continuous_basis_replay(&with_uw, &frames).unwrap();
        assert_eq!(rep_uw.entries_filled, 0);
        assert_eq!(rep_uw.single_leg_orphans, 1);
        assert_eq!(rep_uw.orphan_unwind_fills, 1);
        assert!(rep_uw.orphan_max_hold_ms >= 100);
        // 0.99 qty * (99.85 - 99.90) = -0.0495 USD (matches ledger net_cash_usd).
        assert!((rep_uw.orphan_unwind_pnl_usd - (-0.0495)).abs() <= 1e-6);
        assert!((rep_uw.orphan_unwind_pnl_usd - rep_uw.net_cash_usd).abs() <= 1e-9);
        assert!(rep_uw.terminal_inv_primary.abs() <= 1e-12);
        assert!(rep_uw.terminal_inv_hedge.abs() <= 1e-12);
    }

    #[test]
    fn worst_case_residual_reserve_500_blocks_excess_exposure_and_prevents_overlapping_entries() {
        let frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_050, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_100, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_200, "99.88", "99.90", "100.12", "100.14", None),
        ];

        // 1. $500 worst-case residual reserve blocks $600 clip, allows $400 clip.
        let mut cfg_600 = latency_test_base_config();
        cfg_600.core.clip_usd = 600.0;
        cfg_600.core.max_notional_usd = 1_000.0;
        cfg_600.core.max_order_usd = 1_000.0;
        cfg_600.core.max_total_notional_usd = 1_000.0;
        cfg_600
            .execution_latency
            .max_worst_case_residual_notional_usd = Some(500.0);
        let rep_blocked = run_continuous_basis_replay(&cfg_600, &frames).unwrap();
        assert_eq!(rep_blocked.entries_filled, 0);
        assert!(rep_blocked.residual_reserve_blocked_entries >= 1);

        let mut cfg_400 = cfg_600.clone();
        cfg_400.core.clip_usd = 400.0;
        cfg_400.execution_latency.primary_order_delay_ms = 200;
        cfg_400.execution_latency.hedge_order_delay_ms = 200;
        let rep_ok = run_continuous_basis_replay(&cfg_400, &frames).unwrap();
        // 2. Overlapping-entry lock: even with 4 ticks at 2000/2050/2100/2200 and max_notional=1000,
        // while pending_legs is active during [2000, 2200), NO duplicate entries stack (entries_filled == 1, NOT 2 or 4!).
        assert_eq!(rep_ok.entries_filled, 1);
        assert_eq!(rep_ok.residual_reserve_blocked_entries, 0);
        // clip_usd=400 / h_bound=100.12 floors to 3.99 (single entry, not 2 or 4 stacked!).
        assert!((rep_ok.terminal_inv_primary - 3.99).abs() <= 1e-6);
        assert!((rep_ok.terminal_inv_hedge + 3.99).abs() <= 1e-6);
    }

    #[test]
    fn partial_leg2_entry_and_missed_exit_leg2_both_trigger_orphan_unwind_and_halt_drain_flatten() {
        // 1. Partial Leg 2 entry fill: at t=2000 Primary fills 0.99; Hedge arrives at t=2020 when
        // depth dropped to 0.40 -> net_res = +0.59. OrphanUnwind at t=2150 reduces Primary by 0.59 -> 0.40/-0.40.
        let f_entry = mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None);
        let h_partial = NormalizedLegBook::from_l1(
            2_020,
            2_020,
            dec_s("100.12"),
            dec_s("0.40"),
            dec_s("100.14"),
            dec_s("5"),
        )
        .unwrap();
        let f_leg2 = BasisReplayFrame {
            now_ms: 2_020,
            primary: NormalizedLegBook::from_l1(
                2_020,
                2_020,
                dec_s("99.88"),
                dec_s("5"),
                dec_s("99.90"),
                dec_s("5"),
            )
            .unwrap(),
            hedge: h_partial.clone(),
            reference_oracle_px: Some(dec_s("100.00")),
            regime: SessionRegime::OffHours,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        };
        let mut h_unwind = h_partial;
        h_unwind.source_ms = 2_150;
        h_unwind.receipt_ms = 2_150;
        let f_unwind = BasisReplayFrame {
            now_ms: 2_150,
            primary: NormalizedLegBook::from_l1(
                2_150,
                2_150,
                dec_s("99.89"),
                dec_s("5"),
                dec_s("99.91"),
                dec_s("5"),
            )
            .unwrap(),
            hedge: h_unwind,
            reference_oracle_px: Some(dec_s("100.00")),
            regime: SessionRegime::OffHours,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        };
        let mut cfg_partial = latency_test_base_config();
        cfg_partial.execution_latency.hedge_order_delay_ms = 20;
        cfg_partial.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
        cfg_partial.execution_latency.orphan_unwind = OrphanUnwindConfig {
            enabled: true,
            unwind_delay_ms: 100,
            protective_limit_bps: 8.0,
            max_retries: 3,
            retry_interval_ms: 100,
            max_hold_ms: 1_000,
        };
        let rep_partial =
            run_continuous_basis_replay(&cfg_partial, &[f_entry, f_leg2, f_unwind]).unwrap();
        assert_eq!(rep_partial.entries_filled, 1);
        assert_eq!(rep_partial.single_leg_orphans, 1);
        assert!(rep_partial.orphan_unwind_fills >= 1);
        assert!((rep_partial.terminal_inv_primary + rep_partial.terminal_inv_hedge).abs() <= 1e-9);
        assert!((rep_partial.terminal_inv_primary - 0.40).abs() <= 1e-6);
        assert!((rep_partial.terminal_inv_hedge + 0.40).abs() <= 1e-6);

        // 2. Exit Leg 2 miss -> OrphanUnwind targets surviving Hedge leg (`reduce_only = true`).
        // At t=3000 exit dispatches Primary sell; at t=3020 Hedge ask jumps to 101.00 causing Leg 2 miss;
        // at t=3150 OrphanUnwind buys back Hedge reduce-only -> 0/0!
        let f_exit_open = mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None);
        let f_exit_open_l2 = mk_frame(2_020, "99.88", "99.90", "100.12", "100.14", None);
        let f_exit_start = BasisReplayFrame {
            now_ms: 3_000,
            primary: NormalizedLegBook::from_l1(
                3_000,
                3_000,
                dec_s("100.15"),
                dec_s("5"),
                dec_s("100.17"),
                dec_s("5"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                3_000,
                3_000,
                dec_s("99.98"),
                dec_s("5"),
                dec_s("100.00"),
                dec_s("5"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.05")),
            regime: SessionRegime::OffHours,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        };
        let mut f_exit_miss = f_exit_start.clone();
        f_exit_miss.now_ms = 3_020;
        f_exit_miss.primary.source_ms = 3_020;
        f_exit_miss.primary.receipt_ms = 3_020;
        f_exit_miss.hedge = NormalizedLegBook::from_l1(
            3_020,
            3_020,
            dec_s("100.98"),
            dec_s("5"),
            dec_s("101.00"),
            dec_s("5"),
        )
        .unwrap();
        let mut f_exit_uw = mk_frame(3_150, "99.99", "100.01", "99.99", "100.01", None);
        f_exit_uw.reference_oracle_px = Some(dec_s("100.00"));
        let mut f_exit_uw2 = mk_frame(3_180, "99.99", "100.01", "99.99", "100.01", None);
        f_exit_uw2.reference_oracle_px = Some(dec_s("100.00"));
        let mut cfg_exit = cfg_partial;
        cfg_exit.core.slippage_bps = 1.0;
        let rep_exit = run_continuous_basis_replay(
            &cfg_exit,
            &[
                f_exit_open,
                f_exit_open_l2,
                f_exit_start,
                f_exit_miss,
                f_exit_uw,
                f_exit_uw2,
            ],
        )
        .unwrap();
        assert_eq!(rep_exit.entries_filled, 1);
        assert!(rep_exit.single_leg_orphans >= 1);
        assert!(rep_exit.orphan_unwind_fills >= 1);
        assert!(rep_exit.terminal_inv_primary.abs() <= 1e-6);
        assert!(rep_exit.terminal_inv_hedge.abs() <= 1e-6);

        // 3. Native Ledger B + active terminal drain flatten:
        // Without drain: enters at 2000 and stays open at 4000; native Ledger B computes exact MTM.
        let f_open = mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None);
        let f_hold = mk_frame(4_000, "99.95", "99.97", "100.05", "100.07", None);
        let f_drain = mk_frame(11_000, "99.98", "100.00", "100.02", "100.04", None);
        let mut cfg_nodrain = latency_test_base_config();
        cfg_nodrain.primary_taker_fee_bps = 1.0;
        cfg_nodrain.hedge_taker_fee_bps = 0.0;
        cfg_nodrain.execution_latency.drain_flatten_positions = false;
        let rep_nodrain = run_continuous_basis_replay(
            &cfg_nodrain,
            &[f_open.clone(), f_hold.clone(), f_drain.clone()],
        )
        .unwrap();
        assert!((rep_nodrain.terminal_inv_primary - 0.99).abs() <= 1e-6);
        assert!((rep_nodrain.terminal_inv_hedge + 0.99).abs() <= 1e-6);
        assert!(rep_nodrain.terminal_closable_l1);
        assert!(rep_nodrain.terminal_mtm_unrealized_usd.is_finite());
        assert!(
            (rep_nodrain.terminal_net_equity_delta_usd
                - (rep_nodrain.net_cash_usd + rep_nodrain.terminal_mtm_unrealized_usd))
                .abs()
                <= 1e-12
        );

        let mut cfg_drain = cfg_nodrain;
        cfg_drain.execution_latency.drain_flatten_positions = true;
        let rep_drain =
            run_continuous_basis_replay(&cfg_drain, &[f_open, f_hold, f_drain]).unwrap();
        assert!(rep_drain.drain_flatten_fills >= 2);
        assert!(rep_drain.terminal_inv_primary.abs() <= 1e-9);
        assert!(rep_drain.terminal_inv_hedge.abs() <= 1e-9);
        assert!(rep_drain.terminal_mtm_unrealized_usd.abs() <= 1e-9);
        assert!((rep_drain.net_cash_usd - rep_nodrain.terminal_net_equity_delta_usd).abs() <= 1e-6);

        // 4. HaltAndFlatten actively flattens instead of deadlocking forever.
        // At t=3000, ADL wipes Hedge while Primary bid depth is momentarily 0.0001 -> EmergencyReducePrimary
        // fails to clear delta; at t=3030 (> halt_sla_ms=20), BasisCoreEngine emits HaltAndFlatten and
        // basis_replay flattens Primary cleanly once liquidity returns!
        let f1 = mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None);
        let mut f2_adl = BasisReplayFrame {
            now_ms: 3_000,
            primary: NormalizedLegBook::from_l1(
                3_000,
                3_000,
                dec_s("99.99"),
                dec_s("0.0001"),
                dec_s("100.01"),
                dec_s("10"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                3_000,
                3_000,
                dec_s("99.99"),
                dec_s("10"),
                dec_s("100.01"),
                dec_s("10"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.00")),
            regime: SessionRegime::OffHours,
            primary_lease_ok: true,
            adl_shock: Some(AdlShockEvent {
                leg: PairedLeg::Hedge,
                cut_fraction: 1.0,
            }),
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        };
        f2_adl.adl_shock = Some(AdlShockEvent {
            leg: PairedLeg::Hedge,
            cut_fraction: 1.0,
        });
        let f3 = mk_frame(3_030, "99.99", "100.01", "99.99", "100.01", None);
        let f4 = mk_frame(3_300, "99.99", "100.01", "99.99", "100.01", None);
        let mut cfg_halt = latency_test_base_config();
        cfg_halt.core.residual_policy = ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg;
        cfg_halt.core.adl_delta_breaker = AdlDeltaBreakerConfig {
            max_unplanned_delta_ratio: 0.01,
            dust_base: 0.0001,
            response_sla_ms: 10,
            halt_sla_ms: 20,
        };
        let rep_halt = run_continuous_basis_replay(&cfg_halt, &[f1, f2_adl, f3, f4]).unwrap();
        assert_eq!(rep_halt.adl_halt_count, 1);
        assert!(rep_halt.terminal_inv_primary.abs() <= 1e-9);
        assert!(rep_halt.terminal_inv_hedge.abs() <= 1e-9);
    }

    #[test]
    fn basis_replay_propagates_toxicity_counter_and_dynamic_session_bands() {
        let mut cfg = latency_test_base_config();
        cfg.use_dynamic_session_regime = true;
        cfg.core.session_bands = Some(crate::strategy::basis_core::BasisSessionBandsConfig {
            enabled: true,
            us_rth: crate::strategy::basis_core::BasisSessionBandParams {
                entry_bp: 5.0,
                exit_bp: 0.0,
                max_entry_bp: 30.0,
                slippage_bps: 8.0,
                persist_ms: Some(0),
            },
            non_rth: crate::strategy::basis_core::BasisSessionBandParams {
                entry_bp: 15.0,
                exit_bp: 0.0,
                max_entry_bp: 40.0,
                slippage_bps: 10.0,
                persist_ms: Some(0),
            },
        });
        cfg.core.toxicity_guard = crate::strategy::basis_core::BasisToxicityGuardConfig {
            enabled: true,
            max_entry_primary_age_ms: 500,
            max_entry_hedge_age_ms: 500,
            max_entry_combined_spread_bps: 8.0,
            jump_window_ms: 2_000,
            max_hedge_abs_move_bps: 10.0,
        };
        let mut f1 = mk_frame(2_000, "99.80", "100.00", "100.20", "100.22", None); // wide 22 bp spread -> blocked
        f1.regime = SessionRegime::UsRth;
        let mut f2 = mk_frame(3_000, "99.98", "100.00", "100.09", "100.11", None); // -11 bp hedge move in 1s -> blocked by velocity
        f2.regime = SessionRegime::UsRth;
        let mut f3 = mk_frame(6_000, "99.98", "100.00", "100.09", "100.11", None); // +9 bp after jump_window_ms=2_000 decays -> enters in UsRth!
        f3.regime = SessionRegime::UsRth;
        let rep = run_continuous_basis_replay(&cfg, &[f1, f2, f3]).unwrap();
        assert_eq!(rep.toxicity_blocked_entries, 2);
        assert_eq!(rep.entries_filled, 1);

        // If frame is OffHours (entry_bp = 15.0), +9 bp must NOT enter even with clean books.
        let f4 = mk_frame(6_000, "99.98", "100.00", "100.09", "100.11", None);
        let rep_off = run_continuous_basis_replay(&cfg, &[f4]).unwrap();
        assert_eq!(rep_off.entries_filled, 0);
    }

    #[test]
    fn portfolio_replay_shares_lighter_40_create_quota_across_symbols_and_exempts_exits() {
        let mut cfg = latency_test_base_config();
        cfg.core.persist_ms = 0;
        cfg.core.entry_bp = 5.0;
        cfg.core.exit_bp = 0.0;
        cfg.core.clip_usd = 50.0;
        cfg.core.max_notional_usd = 500.0;
        cfg.core.max_order_usd = 50.0;
        cfg.core.max_total_notional_usd = 500.0;
        cfg.window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 10_000,
            drain_end_ms: 10_000,
        };

        let shared_budget =
            ReplayLegBudgetConfig::LighterStandard(LighterStandardLegBudgetConfig {
                window_ms: 60_000,
                max_creates_per_window: 4,
                max_cancels_per_window: 40,
                max_rest_per_window: 60,
                entry_soft_cap_pct: 50, // soft cap = 2 creates across ALL symbols
                cooldown_ms_on_rate_limit: 60_000,
                max_consecutive_rate_limits_before_halt: 3,
            });
        let manifest = PortfolioReplayManifest {
            shared_hedge_budget: Some(shared_budget),
            portfolio_max_gross_notional_usd: None,
            entries: vec![
                PortfolioSymbolSpec {
                    symbol: "SYM_A".to_owned(),
                    venue_pair: "trade_xyz_x_lighter".to_owned(),
                    config_path: PathBuf::from("a.json"),
                    tape_path: PathBuf::from("a.ndjson"),
                    ..Default::default()
                },
                PortfolioSymbolSpec {
                    symbol: "SYM_B".to_owned(),
                    venue_pair: "trade_xyz_x_lighter".to_owned(),
                    config_path: PathBuf::from("b.json"),
                    tape_path: PathBuf::from("b.ndjson"),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        // Both SYM_A and SYM_B want to enter 2 times within 60s; independent quota would allow 4 entries,
        // shared quota soft_cap = 2 only permits 2 total entries across A+B, while still allowing exits!
        let f_a1 = mk_frame(2_000, "99.98", "100.00", "100.12", "100.14", None); // enter A #1
        let f_b1 = mk_frame(2_010, "99.98", "100.00", "100.12", "100.14", None); // enter B #1 -> shared creates = 2 (at soft cap)
        let f_a2 = mk_frame(3_000, "99.98", "100.00", "100.15", "100.17", None); // ladder A #2 -> blocked by shared quota!
        let f_b2 = mk_frame(3_010, "99.98", "100.00", "100.15", "100.17", None); // ladder B #2 -> blocked by shared quota!
        let f_a_exit = mk_frame(4_000, "100.05", "100.07", "99.98", "100.00", None); // exit A #1 -> MUST be exempt!
        let f_b_exit = mk_frame(4_010, "100.05", "100.07", "99.98", "100.00", None); // exit B #1 -> MUST be exempt!

        let rep = run_portfolio_basis_replay(
            &manifest,
            &[cfg.clone(), cfg],
            vec![vec![f_a1, f_a2, f_a_exit], vec![f_b1, f_b2, f_b_exit]],
        )
        .unwrap();

        assert_eq!(rep.symbol_count, 2);
        assert_eq!(rep.total_entries_filled, 2);
        assert_eq!(rep.total_exits_filled, 2);
        assert_eq!(rep.total_rate_limit_blocked_entries, 2);
        assert_eq!(rep.unhedged_terminal_residual_symbols, 0);
    }

    #[test]
    fn portfolio_replay_enforces_shared_gross_notional_cap_without_blocking_exits() {
        let mut cfg = latency_test_base_config();
        cfg.core.persist_ms = 0;
        cfg.core.entry_bp = 5.0;
        cfg.core.exit_bp = 0.0;
        cfg.core.clip_usd = 50.0;
        cfg.window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 10_000,
            drain_end_ms: 10_000,
        };

        // One paired clip = ~$50 primary + ~$50 hedge = ~$100 gross notional.
        // Cap = $150 allows 1 pair across portfolio, blocks 2nd symbol entry, yet allows 1st symbol exit.
        let manifest = PortfolioReplayManifest {
            shared_hedge_budget: None,
            portfolio_max_gross_notional_usd: Some(150.0),
            entries: vec![
                PortfolioSymbolSpec {
                    symbol: "SYM_A".to_owned(),
                    venue_pair: "trade_xyz_x_lighter".to_owned(),
                    config_path: PathBuf::from("a.json"),
                    tape_path: PathBuf::from("a.ndjson"),
                    ..Default::default()
                },
                PortfolioSymbolSpec {
                    symbol: "SYM_B".to_owned(),
                    venue_pair: "trade_xyz_x_lighter".to_owned(),
                    config_path: PathBuf::from("b.json"),
                    tape_path: PathBuf::from("b.ndjson"),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let f_a1 = mk_frame(2_000, "99.98", "100.00", "100.12", "100.14", None); // enter A
        let f_b1 = mk_frame(2_500, "99.98", "100.00", "100.12", "100.14", None); // B blocked by $150 gross cap
        let f_a_exit = mk_frame(3_000, "100.05", "100.07", "99.98", "100.00", None); // A exits freely -> gross drops to 0
        let f_b2 = mk_frame(3_500, "99.98", "100.00", "100.12", "100.14", None); // now B enters!

        let rep = run_portfolio_basis_replay(
            &manifest,
            &[cfg.clone(), cfg],
            vec![vec![f_a1, f_a_exit], vec![f_b1, f_b2]],
        )
        .unwrap();

        assert_eq!(rep.total_portfolio_notional_blocked_entries, 1);
        assert_eq!(rep.symbols[0].report.exits_filled, 1);
        assert_eq!(rep.symbols[1].report.entries_filled, 1);
        assert!(rep.peak_portfolio_gross_notional_usd <= 150.0);
    }

    #[test]
    fn portfolio_replay_in_flight_reservation_strictly_bounds_gross_cap() {
        for (p_delay, h_delay) in [(10, 310), (310, 310)] {
            let mut cfg = latency_test_base_config();
            cfg.core.persist_ms = 0;
            cfg.core.entry_bp = 5.0;
            cfg.core.exit_bp = 0.0;
            cfg.core.clip_usd = 50.0;
            cfg.core.max_notional_usd = 200.0;
            cfg.core.max_order_usd = 50.0;
            cfg.core.max_total_notional_usd = 200.0;
            cfg.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
            cfg.execution_latency.sequential_first_leg = PairedLeg::Primary;
            cfg.execution_latency.primary_order_delay_ms = p_delay;
            cfg.execution_latency.hedge_order_delay_ms = h_delay;
            cfg.execution_latency.cancel_delay_ms = 0;
            cfg.execution_latency.max_worst_case_residual_notional_usd = None;
            cfg.window = ReplayWindowSpec {
                warmup_start_ms: 1_000,
                eval_start_ms: 1_000,
                eval_end_ms: 10_000,
                drain_end_ms: 10_000,
            };

            let manifest = PortfolioReplayManifest {
                shared_hedge_budget: None,
                portfolio_max_gross_notional_usd: Some(200.0),
                entries: ["SYM_A", "SYM_B", "SYM_C", "SYM_D"]
                    .into_iter()
                    .map(|sym| PortfolioSymbolSpec {
                        symbol: sym.to_owned(),
                        venue_pair: "trade_xyz_x_lighter".to_owned(),
                        config_path: PathBuf::from(format!("{sym}.json")),
                        tape_path: PathBuf::from(format!("{sym}.ndjson")),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };

            let streams = [0_u64, 5, 10, 15]
                .into_iter()
                .map(|off| {
                    vec![
                        mk_frame(2_000 + off, "99.98", "100.00", "100.12", "100.14", None),
                        mk_frame(2_500 + off, "99.98", "100.00", "100.12", "100.14", None),
                        mk_frame(3_000 + off, "99.98", "100.00", "100.12", "100.14", None),
                    ]
                })
                .collect();

            let rep = run_portfolio_basis_replay(
                &manifest,
                &[cfg.clone(), cfg.clone(), cfg.clone(), cfg],
                streams,
            )
            .unwrap();

            assert!(
                rep.peak_portfolio_reserved_gross_notional_usd <= 200.01,
                "delay=({p_delay},{h_delay}) reserved peak {} exceeded 200",
                rep.peak_portfolio_reserved_gross_notional_usd
            );
            assert!(
                rep.peak_portfolio_gross_notional_usd <= 200.01,
                "delay=({p_delay},{h_delay}) filled gross peak {} exceeded 200",
                rep.peak_portfolio_gross_notional_usd
            );
            assert!(
                rep.total_portfolio_notional_blocked_entries > 0,
                "delay=({p_delay},{h_delay}) expected portfolio gross cap to block 3rd/4th concurrent entries"
            );
            assert_eq!(rep.total_entries_filled, 2);
        }
    }

    #[test]
    fn portfolio_replay_matches_single_symbol_bit_for_bit_when_unconstrained() {
        let mut cfg = latency_test_base_config();
        cfg.core.persist_ms = 0;
        cfg.core.entry_bp = 5.0;
        cfg.core.exit_bp = 0.0;
        cfg.window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 10_000,
            drain_end_ms: 10_000,
        };

        let frames = vec![
            mk_frame(2_000, "99.98", "100.00", "100.12", "100.14", None),
            mk_frame(3_000, "100.04", "100.06", "99.99", "100.01", None),
        ];
        let single = run_continuous_basis_replay(&cfg, &frames).unwrap();
        let manifest = PortfolioReplayManifest {
            shared_hedge_budget: None,
            portfolio_max_gross_notional_usd: None,
            entries: vec![PortfolioSymbolSpec {
                symbol: "NVDA".to_owned(),
                venue_pair: "entropy_x_lighter".to_owned(),
                config_path: PathBuf::from("nvda.json"),
                tape_path: PathBuf::from("nvda.ndjson"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let port = run_portfolio_basis_replay(&manifest, &[cfg], vec![frames]).unwrap();
        assert_eq!(port.symbols.len(), 1);
        assert_eq!(port.symbols[0].report, single);
        assert!((port.portfolio_net_cash_usd - single.net_cash_usd).abs() < 1e-12);
        assert!(
            (port.portfolio_terminal_net_equity_delta_usd - single.terminal_net_equity_delta_usd)
                .abs()
                < 1e-12
        );
    }

    #[test]
    fn portfolio_replay_entry_reserved_stays_within_cap_when_mtm_drifts_above_cap() {
        let mut cfg = latency_test_base_config();
        cfg.core.persist_ms = 0;
        cfg.core.entry_bp = 5.0;
        cfg.core.exit_bp = 20.0; // prevent exit during upward MTM drift
        cfg.core.clip_usd = 50.0;
        cfg.core.max_notional_usd = 100.0;
        cfg.core.max_order_usd = 50.0;
        cfg.core.max_total_notional_usd = 100.0;
        cfg.window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 10_000,
            drain_end_ms: 10_000,
        };

        let manifest = PortfolioReplayManifest {
            shared_hedge_budget: None,
            portfolio_max_gross_notional_usd: Some(200.0),
            entries: ["SYM_A", "SYM_B"]
                .into_iter()
                .map(|sym| PortfolioSymbolSpec {
                    symbol: sym.to_owned(),
                    venue_pair: "entropy_x_lighter".to_owned(),
                    config_path: PathBuf::from(format!("{sym}.json")),
                    tape_path: PathBuf::from(format!("{sym}.ndjson")),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };

        // SYM_A & SYM_B enter ~$98.06 each (~$196.12 total <= $200 cap).
        // Then both legs drift +5% to ~105.00 so MTM gross exceeds $200 while entry-cost stays <= $200.
        let s_a = vec![
            mk_frame(2_000, "99.98", "100.00", "100.12", "100.14", None),
            mk_frame(3_000, "104.99", "105.01", "105.00", "105.02", None),
        ];
        let s_b = vec![
            mk_frame(2_100, "99.98", "100.00", "100.12", "100.14", None),
            mk_frame(3_100, "104.99", "105.01", "105.00", "105.02", None),
        ];

        let rep = run_portfolio_basis_replay(&manifest, &[cfg.clone(), cfg], vec![s_a, s_b])
            .expect("portfolio replay should succeed");

        assert_eq!(rep.total_entries_filled, 2);
        assert!(
            rep.peak_portfolio_entry_reserved_gross_notional_usd > 190.0
                && rep.peak_portfolio_entry_reserved_gross_notional_usd <= 200.0,
            "entry-reserved peak {} must stay <= cap 200.0",
            rep.peak_portfolio_entry_reserved_gross_notional_usd
        );
        assert!(
            rep.peak_portfolio_gross_notional_usd > 200.0,
            "MTM gross peak {} expected > 200.0 after +5% price drift",
            rep.peak_portfolio_gross_notional_usd
        );
        assert!(
            rep.peak_portfolio_reserved_gross_notional_usd > 200.0,
            "MTM reserved peak {} expected > 200.0 after +5% price drift",
            rep.peak_portfolio_reserved_gross_notional_usd
        );
        assert!(
            rep.mtm_drift_above_cap_events > 0,
            "expected mtm_drift_above_cap_events > 0 when MTM exceeds cap while entry-reserved stays within cap"
        );
    }

    #[test]
    fn synthetic_rate_limit_burst_blocks_entries_for_60s_while_allowing_exits_and_orphan_unwind() {
        let mut cfg = latency_test_base_config();
        cfg.core.persist_ms = 0;
        cfg.core.entry_bp = 5.0;
        cfg.core.exit_bp = 0.0;
        cfg.core.clip_usd = 50.0;
        cfg.window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 80_000,
            drain_end_ms: 80_000,
        };

        let shared_budget =
            ReplayLegBudgetConfig::LighterStandard(LighterStandardLegBudgetConfig {
                window_ms: 60_000,
                max_creates_per_window: 40,
                max_cancels_per_window: 40,
                max_rest_per_window: 60,
                entry_soft_cap_pct: 100,
                cooldown_ms_on_rate_limit: 60_000,
                max_consecutive_rate_limits_before_halt: 3,
            });
        let manifest = PortfolioReplayManifest {
            shared_hedge_budget: Some(shared_budget),
            portfolio_max_gross_notional_usd: None,
            synthetic_rate_limit_bursts: vec![SyntheticRateLimitBurst {
                trigger_at_ms: 3_000,
                leg: PairedLeg::Hedge,
                retry_after_ms: None,
            }],
            entries: vec![
                PortfolioSymbolSpec {
                    symbol: "SYM_A".to_owned(),
                    venue_pair: "entropy_x_lighter".to_owned(),
                    config_path: PathBuf::from("a.json"),
                    tape_path: PathBuf::from("a.ndjson"),
                    ..Default::default()
                },
                PortfolioSymbolSpec {
                    symbol: "SYM_B".to_owned(),
                    venue_pair: "entropy_x_lighter".to_owned(),
                    config_path: PathBuf::from("b.json"),
                    tape_path: PathBuf::from("b.ndjson"),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let s_a = vec![
            mk_frame(2_000, "99.98", "100.00", "100.12", "100.14", None), // enters before 429
            mk_frame(5_000, "100.05", "100.07", "99.98", "100.00", None), // exits during 60s 429 cooldown
        ];
        let s_b = vec![
            mk_frame(4_000, "99.98", "100.00", "100.12", "100.14", None), // blocked during 60s 429 cooldown
            mk_frame(64_000, "99.98", "100.00", "100.12", "100.14", None), // allowed after 60s cooldown (3000 + 60000 = 63000)
        ];

        let rep = run_portfolio_basis_replay(&manifest, &[cfg.clone(), cfg], vec![s_a, s_b])
            .expect("portfolio 429 burst replay should succeed");

        assert_eq!(rep.symbols[0].report.entries_filled, 1);
        assert_eq!(rep.symbols[0].report.exits_filled, 1);
        assert_eq!(rep.symbols[1].report.rate_limit_blocked_entries, 1);
        assert_eq!(rep.symbols[1].report.entries_filled, 1);

        // Also verify orphan unwind remains strictly exempt during 60s 429 cooldown.
        let mut uw_cfg = latency_test_base_config();
        uw_cfg.core.persist_ms = 0;
        uw_cfg.core.entry_bp = 5.0;
        uw_cfg.core.exit_bp = 0.0;
        uw_cfg.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
        uw_cfg.execution_latency.sequential_first_leg = PairedLeg::Primary;
        uw_cfg.execution_latency.primary_order_delay_ms = 0;
        uw_cfg.execution_latency.hedge_order_delay_ms = 50;
        uw_cfg.execution_latency.orphan_unwind = OrphanUnwindConfig {
            enabled: true,
            unwind_delay_ms: 10,
            protective_limit_bps: 20.0,
            max_retries: 3,
            retry_interval_ms: 10,
            max_hold_ms: 1_000,
        };
        uw_cfg.execution_latency.primary_order_budget = Some(shared_budget);
        uw_cfg.execution_latency.hedge_order_budget = Some(shared_budget);
        uw_cfg.execution_latency.synthetic_rate_limit_bursts = vec![SyntheticRateLimitBurst {
            trigger_at_ms: 2_020,
            leg: PairedLeg::Primary,
            retry_after_ms: None,
        }];
        uw_cfg.window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 10_000,
            drain_end_ms: 10_000,
        };

        let uw_frames = vec![
            mk_frame(2_000, "99.98", "100.00", "100.12", "100.14", None), // Primary fills immediately, Hedge queued for 2050
            mk_frame(2_020, "99.98", "100.00", "100.12", "100.14", None), // 429 burst hits Primary
            mk_frame(2_050, "99.98", "100.00", "99.50", "99.52", None), // Hedge misses -> arms Primary orphan unwind
            mk_frame(2_060, "99.98", "100.00", "99.50", "99.52", None), // Primary orphan unwind executes despite 429 cooldown!
            mk_frame(3_000, "99.98", "100.00", "100.12", "100.14", None), // New entry blocked by 429 cooldown
        ];
        let uw_rep = run_continuous_basis_replay(&uw_cfg, &uw_frames)
            .expect("orphan unwind under 429 burst should succeed");
        assert_eq!(uw_rep.single_leg_orphans, 1);
        assert_eq!(uw_rep.orphan_unwind_fills, 1);
        assert_eq!(uw_rep.rate_limit_blocked_entries, 1);
        assert!(uw_rep.terminal_inv_primary.abs() <= 1e-12);
    }

    #[test]
    fn deterministic_jitter_seed_reproducibility_and_default_bit_parity() {
        let mut base_cfg = latency_test_base_config();
        base_cfg.core.persist_ms = 0;
        base_cfg.core.entry_bp = 5.0;
        base_cfg.core.exit_bp = 0.0;
        base_cfg.execution_latency.execution_mode = ReplayExecutionMode::Simultaneous;
        base_cfg.execution_latency.primary_order_delay_ms = 0;
        base_cfg.execution_latency.hedge_order_delay_ms = 0;
        base_cfg.window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 10_000,
            drain_end_ms: 10_000,
        };

        let frames = vec![
            mk_frame(2_000, "99.98", "100.00", "100.12", "100.14", None), // attractive entry
            mk_frame(2_030, "99.98", "100.00", "99.80", "99.82", None), // hedge bid drops -> delayed arrival > 30ms misses!
            mk_frame(2_120, "100.05", "100.07", "99.98", "100.00", None), // exit opportunity
        ];

        let baseline = run_continuous_basis_replay(&base_cfg, &frames).unwrap();

        let mut zero_jitter_cfg = base_cfg.clone();
        zero_jitter_cfg.execution_latency.jitter_seed = Some(42);
        zero_jitter_cfg.execution_latency.order_delay_jitter_ms = 0;
        assert_eq!(
            run_continuous_basis_replay(&zero_jitter_cfg, &frames).unwrap(),
            baseline
        );

        let mut jitter_cfg_a = base_cfg.clone();
        jitter_cfg_a.execution_latency.jitter_seed = Some(12345);
        jitter_cfg_a.execution_latency.order_delay_jitter_ms = 80;
        let run1 = run_continuous_basis_replay(&jitter_cfg_a, &frames).unwrap();
        let run2 = run_continuous_basis_replay(&jitter_cfg_a, &frames).unwrap();
        assert_eq!(
            run1, run2,
            "same SplitMix64 jitter seed must be bit-identical"
        );

        // Verify jitter actually alters execution outcomes vs zero-delay baseline when delay > 0.
        assert!(
            run1.delayed_order_misses > 0 || run1 != baseline,
            "non-zero jitter should perturb arrival timing vs zero-delay baseline"
        );
    }

    #[test]
    fn portfolio_quota_priority_admits_high_edge_and_blocks_low_edge_at_high_water() {
        let mut cfg = latency_test_base_config();
        cfg.core.persist_ms = 0;
        cfg.core.entry_bp = 5.0;
        cfg.core.exit_bp = 20.0;
        cfg.core.clip_usd = 50.0;
        cfg.core.max_notional_usd = 400.0;
        cfg.core.max_order_usd = 50.0;
        cfg.core.max_total_notional_usd = 400.0;
        cfg.window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 20_000,
            drain_end_ms: 20_000,
        };

        // Shared quota max = 4 creates/60s, high_water_pct = 50% (exceeded once 3/4 = 75% used).
        // Also cap = $500, notional_reserve_frac = 0.25 (below 25% headroom also triggers extra edge).
        let manifest = PortfolioReplayManifest {
            shared_hedge_budget: Some(ReplayLegBudgetConfig::SlidingWindow(OrderBudgetConfig {
                window_ms: 60_000,
                max_weight_per_window: 4,
                entry_soft_cap_pct: 100,
                cooldown_ms_on_rate_limit: 60_000,
                max_consecutive_rate_limits_before_halt: 3,
            })),
            portfolio_max_gross_notional_usd: Some(500.0),
            quota_priority: Some(PortfolioQuotaPriorityConfig {
                high_water_pct: 50.0,
                notional_reserve_frac: 0.25,
                high_water_extra_edge_bps: 10.0, // requires 5 + 10 = 15 bps at high water
            }),
            entries: vec![
                PortfolioSymbolSpec {
                    symbol: "SYM_A".to_owned(),
                    venue_pair: "entropy_x_lighter".to_owned(),
                    config_path: PathBuf::from("a.json"),
                    tape_path: PathBuf::from("a.ndjson"),
                    ..Default::default()
                },
                PortfolioSymbolSpec {
                    symbol: "SYM_B".to_owned(),
                    venue_pair: "entropy_x_lighter".to_owned(),
                    config_path: PathBuf::from("b.json"),
                    tape_path: PathBuf::from("b.ndjson"),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        // 3 low-edge entries (~8 bps: 100.08/100.00 - 1 = 8 bps) push shared quota to 3/4 = 75% > 50%.
        let s_a = vec![
            mk_frame(2_000, "99.98", "100.00", "100.08", "100.10", None), // used=1 (25%) -> admitted
            mk_frame(3_000, "99.98", "100.00", "100.08", "100.10", None), // used=2 (50%, not >50%) -> admitted
            mk_frame(4_000, "99.98", "100.00", "100.08", "100.10", None), // used=3 (75% > 50%) -> admitted? Wait: checked before dispatch!
            mk_frame(5_000, "99.98", "100.00", "100.08", "100.10", None), // used=3 (75% > 50%) & low edge 8 bps < 15 bps -> BLOCKED!
        ];
        // SYM_B arrives at t=6000 with high edge (~20 bps: 100.20/100.00 - 1 = 20 bps >= 15 bps) -> ADMITTED!
        let s_b = vec![mk_frame(6_000, "99.98", "100.00", "100.20", "100.22", None)];

        let rep = run_portfolio_basis_replay(&manifest, &[cfg.clone(), cfg], vec![s_a, s_b])
            .expect("quota priority replay should succeed");

        assert_eq!(rep.symbols[0].report.entries_filled, 3);
        assert_eq!(rep.symbols[0].portfolio_notional_blocked_entries, 1);
        assert_eq!(rep.symbols[1].report.entries_filled, 1);
        assert_eq!(rep.symbols[1].portfolio_notional_blocked_entries, 0);
    }

    #[test]
    fn portfolio_manifest_backward_compat_json_and_per_entry_overrides() {
        // Legacy JSON without new optional fields must still deserialize cleanly.
        let legacy_json = r#"{
            "portfolio_max_gross_notional_usd": 500.0,
            "entries": [
                {
                    "symbol": "NVDA",
                    "venue_pair": "entropy_x_lighter",
                    "config_path": "nvda.json",
                    "tape_path": "nvda.ndjson"
                }
            ]
        }"#;
        let parsed_legacy: PortfolioReplayManifest =
            serde_json::from_str(legacy_json).expect("legacy manifest JSON must parse");
        parsed_legacy.validate().unwrap();
        assert!(parsed_legacy.quota_priority.is_none());
        assert!(parsed_legacy.synthetic_rate_limit_bursts.is_empty());
        assert!(parsed_legacy.entries[0].max_notional_usd_override.is_none());
        assert!(parsed_legacy.entries[0].clip_usd_override.is_none());

        // Per-entry overrides should scale clip_usd and max_notional_usd within max_order_usd.
        let mut cfg = latency_test_base_config();
        cfg.core.persist_ms = 0;
        cfg.core.entry_bp = 5.0;
        cfg.core.exit_bp = 20.0;
        cfg.core.clip_usd = 50.0;
        cfg.core.max_notional_usd = 100.0;
        cfg.core.max_order_usd = 150.0;
        cfg.core.max_total_notional_usd = 100.0;
        cfg.window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 10_000,
            drain_end_ms: 10_000,
        };

        let override_manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(500.0),
            entries: vec![PortfolioSymbolSpec {
                symbol: "NVDA".to_owned(),
                venue_pair: "entropy_x_lighter".to_owned(),
                config_path: PathBuf::from("nvda.json"),
                tape_path: PathBuf::from("nvda.ndjson"),
                max_notional_usd_override: Some(150.0),
                clip_usd_override: Some(150.0),
                base_imr_fraction: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        let frames = vec![mk_frame(2_000, "99.98", "100.00", "100.12", "100.14", None)];
        let rep =
            run_portfolio_basis_replay(&override_manifest, &[cfg.clone()], vec![frames.clone()])
                .unwrap();
        assert_eq!(rep.total_entries_filled, 1);
        assert!(
            rep.peak_portfolio_entry_reserved_gross_notional_usd > 250.0,
            "clip_usd_override=150 with max_order_usd=150 should produce ~300 paired gross notional, got {}",
            rep.peak_portfolio_entry_reserved_gross_notional_usd
        );

        // User-configured lower max_order_usd cap must not be silently raised by clip_usd_override.
        let mut cfg_capped = cfg;
        cfg_capped.core.max_order_usd = 50.0;
        let rep_capped =
            run_portfolio_basis_replay(&override_manifest, &[cfg_capped], vec![frames]).unwrap();
        assert_eq!(rep_capped.total_entries_filled, 1);
        assert!(
            rep_capped.peak_portfolio_entry_reserved_gross_notional_usd <= 105.0,
            "max_order_usd=50 must cap clip_usd_override=150, got {}",
            rep_capped.peak_portfolio_entry_reserved_gross_notional_usd
        );
    }
}

#[cfg(test)]
#[path = "basis_replay_causality_tests.rs"]
mod causality_tests;
#[cfg(test)]
#[path = "basis_replay_slow_band_tests.rs"]
mod slow_band_tests;
