//! Shared types, constants, configuration, and `L4` projected exposure structs for `passive_internalize`.

use crate::strategy::defense_fsm::DefenseState;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// Fixed `0-DoF` L3 insight expiration for Crypto pairs (ms).
pub const CRYPTO_INSIGHT_TTL_MS: u64 = 250;
/// Fixed `0-DoF` L3 insight expiration for RWA / HIP-3 pairs (ms).
pub const RWA_INSIGHT_TTL_MS: u64 = 500;
/// Hard minimum per-pair equity floor under `$10k` AUM baseline (USD).
pub const MIN_PAIR_EQUITY_USD: f64 = 4_000.0;
/// Fixed Cont-Kukanov-Stoikov 5-level MLOFI exponential decay parameter `eta` (`0 DoF`).
pub const MLOFI_DECAY: f64 = 0.5;
/// Capacity of fixed zero-alloc L3 insight ring buffer.
pub const L3_INSIGHT_RING_CAP: usize = 64;
/// Capacity of fixed zero-alloc markout horizon ring buffer.
pub const MARKOUT_RING_CAP: usize = 32;

/// Asset class determining fixed `0-DoF` L3 insight expiration (`250ms` Crypto vs `500ms` RWA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetRegime {
    Crypto,
    Rwa,
}

impl AssetRegime {
    /// Fixed engineering constant insight TTL (ms), intentionally excluded from DoF budget.
    #[inline]
    pub const fn insight_ttl_ms(self) -> u64 {
        match self {
            Self::Crypto => CRYPTO_INSIGHT_TTL_MS,
            Self::Rwa => RWA_INSIGHT_TTL_MS,
        }
    }
}

/// Stablecoin settlement domain. Mixing domains under `$10k` AUM is gated off unless explicit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettlementDomain {
    Usdc,
    Usdg,
}

/// Fail-closed HIP-3 growth-mode & fee-scale metadata check (`TradeXYZ`, `Entropy`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Hip3GrowthModeGuard {
    pub venue_is_hip3: bool,
    pub growth_mode_enabled: bool,
    pub deployer_fee_scale: f64,
    pub is_delisted: bool,
}

impl Hip3GrowthModeGuard {
    /// Returns `true` only when the symbol is live and within `0.1x` HIP-3 Growth fee terms.
    #[inline]
    pub fn is_eligible(self) -> bool {
        if self.is_delisted {
            return false;
        }
        if !self.venue_is_hip3 {
            return true;
        }
        self.growth_mode_enabled
            && self.deployer_fee_scale.is_finite()
            && self.deployer_fee_scale > 0.0
            && self.deployer_fee_scale <= 1.0
    }
}

/// Strict `<= 10 DoF` unified HFT configuration (Track 01 `4 DoF` + Track 02 `6 DoF`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HftTenDofConfig {
    /// 1. Track 01 fair-basis EMA time constant (ms, `> 0`).
    pub tau_basis_ms: u64,
    /// 2. Track 01 fast-venue basis innovation + scaled MLOFI lead multiplier (`0..=2.0`).
    pub lead_beta: f64,
    /// 3. Track 01 own-fill toxicity impulse added against the filled side (bps, `>= 0`).
    pub self_fill_alpha_bps: f64,
    /// 4. Track 01 adverse markout shield cutoff (bps, `>= 0`; withdraws side when adverse >= cutoff).
    pub markout_threshold_bps: f64,
    /// 5. Track 02 baseline passive half-edge anchored to fair basis (bps, `>= 0`).
    pub e0_bps: f64,
    /// 6. Track 02 passive unwind tilt per clip of net unhedged inventory (bps, `>= 0`).
    pub skew_bps_per_clip: f64,
    /// 7. Track 02 Zone 1 passive internalization max notional (`$50..=$2,000`).
    pub q_internalize_max_usd: f64,
    /// 8. Track 02 minimum fair move required to cancel/replace a resting ALO quote (bps, `>= 0`).
    pub cancel_gate_bps: f64,
    /// 9. Track 02 Zone 2 adverse unrealized PnL emergency IOC threshold (bps, `< 0`).
    pub hazard_ioc_pnl_bps: f64,
    /// 10. Track 02 Zone 2 forced passive holding time-stop (ms, `> 0`).
    pub max_zone1_hold_ms: u64,
}

impl Default for HftTenDofConfig {
    fn default() -> Self {
        Self::rwa_usdc_default()
    }
}

impl HftTenDofConfig {
    /// Conservative pre-registered prior for `USDC/USDC` RWA pairs (`TradeXYZ/Entropy x Lighter`).
    pub const fn rwa_usdc_default() -> Self {
        Self {
            tau_basis_ms: 15_000,
            lead_beta: 0.70,
            self_fill_alpha_bps: 0.60,
            markout_threshold_bps: 1.50,
            e0_bps: 0.55,
            skew_bps_per_clip: 0.35,
            q_internalize_max_usd: 300.0,
            cancel_gate_bps: 0.30,
            hazard_ioc_pnl_bps: -10.0,
            max_zone1_hold_ms: 90_000,
        }
    }

    /// Conservative pre-registered prior for fast Crypto pairs (`T=45s` Zone 1 ceiling).
    pub const fn crypto_usdc_default() -> Self {
        Self {
            tau_basis_ms: 10_000,
            lead_beta: 0.85,
            self_fill_alpha_bps: 0.50,
            markout_threshold_bps: 1.25,
            e0_bps: 0.45,
            skew_bps_per_clip: 0.30,
            q_internalize_max_usd: 300.0,
            cancel_gate_bps: 0.25,
            hazard_ioc_pnl_bps: -9.0,
            max_zone1_hold_ms: 45_000,
        }
    }

    /// Validate bounds across all 10 parameters fail-closed.
    pub fn validate(&self) -> Result<()> {
        ensure!(self.tau_basis_ms > 0, "tau_basis_ms must be > 0");
        ensure!(
            self.lead_beta.is_finite() && (0.0..=2.0).contains(&self.lead_beta),
            "lead_beta must be finite in [0.0, 2.0]"
        );
        ensure!(
            self.self_fill_alpha_bps.is_finite() && self.self_fill_alpha_bps >= 0.0,
            "self_fill_alpha_bps must be finite and >= 0"
        );
        ensure!(
            self.markout_threshold_bps.is_finite() && self.markout_threshold_bps >= 0.0,
            "markout_threshold_bps must be finite and >= 0"
        );
        ensure!(
            self.e0_bps.is_finite() && self.e0_bps >= 0.0,
            "e0_bps must be finite and >= 0"
        );
        ensure!(
            self.skew_bps_per_clip.is_finite() && self.skew_bps_per_clip >= 0.0,
            "skew_bps_per_clip must be finite and >= 0"
        );
        ensure!(
            self.q_internalize_max_usd.is_finite()
                && (50.0..=2_000.0).contains(&self.q_internalize_max_usd),
            "q_internalize_max_usd must be finite in [50.0, 2000.0]"
        );
        ensure!(
            self.cancel_gate_bps.is_finite() && self.cancel_gate_bps >= 0.0,
            "cancel_gate_bps must be finite and >= 0"
        );
        ensure!(
            self.hazard_ioc_pnl_bps.is_finite() && self.hazard_ioc_pnl_bps < 0.0,
            "hazard_ioc_pnl_bps must be finite and < 0"
        );
        ensure!(self.max_zone1_hold_ms > 0, "max_zone1_hold_ms must be > 0");
        Ok(())
    }
}

/// Non-DoF market/infra geometry specification passed into controller ticks.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MarketPairSpec {
    pub regime: AssetRegime,
    pub primary_domain: SettlementDomain,
    pub hedge_domain: SettlementDomain,
    pub allow_cross_domain: bool,
    pub primary_tick_size: f64,
    pub hedge_tick_size: f64,
    pub clip_notional_usd: f64,
    pub max_book_age_ms: u64,
}

impl MarketPairSpec {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.primary_tick_size.is_finite() && self.primary_tick_size > 0.0,
            "primary_tick_size must be > 0"
        );
        ensure!(
            self.hedge_tick_size.is_finite() && self.hedge_tick_size > 0.0,
            "hedge_tick_size must be > 0"
        );
        ensure!(
            self.clip_notional_usd.is_finite() && self.clip_notional_usd > 0.0,
            "clip_notional_usd must be > 0"
        );
        ensure!(self.max_book_age_ms > 0, "max_book_age_ms must be > 0");
        ensure!(
            self.allow_cross_domain || self.primary_domain == self.hedge_domain,
            "cross-domain USDC/USDG quoting requires explicit allow_cross_domain opt-in"
        );
        Ok(())
    }
}

/// Snapshot emitted by [`super::FairBasisShield`] after synchronized L1/MLOFI observations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FairBasisSnapshot {
    pub fair_maker_px: f64,
    pub fair_hedge_px: f64,
    pub ema_basis_log: f64,
    pub mlofi_norm_log: f64,
    pub bid_shield_blocked: bool,
    pub ask_shield_blocked: bool,
}

/// Venue identifier for two-leg inventory internalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairLeg {
    Primary,
    Hedge,
}

/// Intent emitted before sorting by margin impact (`Lean L4`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LegOrderIntent {
    pub leg: PairLeg,
    pub is_buy: bool,
    pub qty: f64,
    pub limit_px: f64,
    pub is_reducing_position: bool,
}

/// Zero-alloc Lean `L4` tracker combining settled inventory with open in-flight orders.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProjectedExposureTracker {
    pub net_primary_qty: f64,
    pub net_hedge_qty: f64,
    pub in_flight_primary_buy: f64,
    pub in_flight_primary_sell: f64,
    pub in_flight_hedge_buy: f64,
    pub in_flight_hedge_sell: f64,
}

impl ProjectedExposureTracker {
    /// Current settled paired unhedged inventory (`primary + hedge`).
    #[inline]
    pub fn net_unhedged_qty(self) -> f64 {
        self.net_primary_qty + self.net_hedge_qty
    }

    /// Projected net delta if all in-flight orders on both asynchronous venues fill (`L4 ProjectedQuantity`).
    #[inline]
    pub fn projected_net_qty(self) -> f64 {
        (self.net_primary_qty + self.in_flight_primary_buy - self.in_flight_primary_sell)
            + (self.net_hedge_qty + self.in_flight_hedge_buy - self.in_flight_hedge_sell)
    }

    /// Effective directional excess including worst-case in-flight direction against flat.
    #[inline]
    pub fn conservative_net_abs_qty(self) -> f64 {
        self.net_unhedged_qty()
            .abs()
            .max(self.projected_net_qty().abs())
    }

    /// Stable in-place sort putting margin-reducing orders strictly ahead of opening orders (`L4`).
    pub fn prioritize_margin_reducing<const N: usize>(
        orders: &mut [LegOrderIntent; N],
        len: usize,
    ) {
        let count = len.min(N);
        let mut i = 1;
        while i < count {
            let mut j = i;
            while j > 0 && orders[j].is_reducing_position && !orders[j - 1].is_reducing_position {
                orders.swap(j - 1, j);
                j -= 1;
            }
            i += 1;
        }
    }
}

/// Fail-closed reason halting new risk-increasing activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InternalizeBlockReason {
    InvalidOrStaleBook,
    ClockRegression,
    GrowthModeDisabled,
    CrossDomainDisabled,
    InsufficientPairEquity,
    DefenseHalted,
}

/// Reason Zone 2 switched to `ProtectedIoc` escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone2EscapeReason {
    InventoryCap,
    HazardPnl,
    MaxHoldTimeout,
}

/// Per-side passive quoting directive under `cancel_gate_bps` queue preservation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuoteDirective {
    Cancel,
    Keep { price: f64 },
    ReplaceOrPlace { price: f64, reduce_only: bool },
}

/// Per-tick decision produced by [`super::PassiveInternalizeController`].
#[derive(Debug, Clone, PartialEq)]
pub enum InternalizeDecision {
    FailClosedHalt(InternalizeBlockReason),
    Zone2ProtectedIoc {
        leg: PairLeg,
        is_buy: bool,
        qty: f64,
        limit_px: f64,
        reduce_only: bool,
        reason: Zone2EscapeReason,
    },
    Zone1Passive {
        primary_bid: QuoteDirective,
        primary_ask: QuoteDirective,
        hedge_bid: QuoteDirective,
        hedge_ask: QuoteDirective,
        fair_maker_px: f64,
        blocked_entries_reason: Option<InternalizeBlockReason>,
    },
}

/// Full zero-alloc snapshot passed into [`super::PassiveInternalizeController::evaluate`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InternalizeTickInput {
    pub now_ms: u64,
    pub primary_source_ms: u64,
    pub hedge_source_ms: u64,
    pub primary_bid: f64,
    pub primary_ask: f64,
    pub hedge_bid: f64,
    pub hedge_ask: f64,
    pub fast_mid: f64,
    pub mlofi_signed: f64,
    pub pair_equity_usd: f64,
    pub defense_state: DefenseState,
    pub growth_guard: Hip3GrowthModeGuard,
    pub exposure: ProjectedExposureTracker,
    pub resting_primary_bid: Option<f64>,
    pub resting_primary_ask: Option<f64>,
    pub resting_hedge_bid: Option<f64>,
    pub resting_hedge_ask: Option<f64>,
}
