//! Causal entry-only Leg-2 (sequential hedge leg) liquidity coverage, freshness,
//! US RTH opening-auction blackout, and Leg-2 jump-velocity guard.
//!
//! Prevents initiating a Leg-1 order when the sequential Leg-2 book lacks sufficient depth
//! cushion, freshness, or price stability (e.g., during the `09:30–09:35 ET` opening auction
//! volatility burst) to absorb the `250-750 ms` transit latency before Leg-2 arrives.
//! Strictly enforced on new entries ONLY — exits and residual reductions remain permanently exempt.

use crate::strategy::rwa_calendar::is_in_nyse_rth_open_guard;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

fn default_leg2_min_coverage_ratio() -> f64 {
    2.0
}

fn default_leg2_l1_only_min_coverage_ratio() -> f64 {
    3.0
}

fn default_leg2_jump_window_ms() -> u64 {
    3_000
}

/// Max allowed opening-auction entry blackout (`30 min`).
const MAX_RTH_OPEN_BLACKOUT_MS: u64 = 1_800_000;
/// Max allowed trailing jump-velocity window (`60 s`) to keep `VecDeque` memory strictly bounded.
const MAX_LEG2_JUMP_WINDOW_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Leg2LiquidityGuardConfig {
    pub enabled: bool,
    /// Minimum ratio `leg2_visible_within_limit / entry_qty` required on multi-level L2 books (`[1.0, 50.0]`).
    #[serde(default = "default_leg2_min_coverage_ratio")]
    pub min_coverage_ratio: f64,
    /// Stricter coverage ratio enforced when Leg-2 has degraded to L1-only (`levels <= 1`).
    /// Set to `0.0` to inherit `min_coverage_ratio`; otherwise must be in `[min_coverage_ratio, 50.0]`.
    #[serde(default = "default_leg2_l1_only_min_coverage_ratio")]
    pub l1_only_min_coverage_ratio: f64,
    /// When `true`, reject new entries whenever Leg-2 has only L1 top-of-book (`levels <= 1`).
    #[serde(default)]
    pub require_l2_depth: bool,
    /// Optional tighter entry-only freshness limit (`ms`) specifically for Leg-2 (`0` disables).
    #[serde(default)]
    pub max_leg2_book_age_ms: u64,
    /// Optional entry-only US equity RTH opening-auction blackout (`ms` after `09:30:00 ET`,
    /// `0` disables, max `1_800_000`). Ignored for non-equity pairs and NYSE holidays/weekends.
    #[serde(default)]
    pub rth_open_blackout_ms: u64,
    /// Trailing causal window (`ms`) for Leg-2 mid-price jump velocity check (`0` disables).
    #[serde(default = "default_leg2_jump_window_ms")]
    pub jump_window_ms: u64,
    /// Entry-only ceiling on peak-to-trough Leg-2 mid move inside `jump_window_ms` (`bps`, `0.0` disables).
    #[serde(default)]
    pub max_leg2_abs_move_bps: f64,
}

/// Optional fee-adaptive & latency-gated US RTH conditional IOC exit rule (`C6_fee_scaled`).
///
/// During [`crate::strategy::kalman_basis::SessionRegime::UsRth`], escalates passive-eligible
/// convergence exits directly to dual-IOC when:
/// 1. The L2-VWAP crossing exit edge is at least `min_edge_bp.max(fee_gap_mult * first_leg_fee_gap_bp)`,
///    automatically tightening back toward passive waiting whenever taker-vs-maker fee gaps widen; and
/// 2. If `max_observed_arrival_ms` is set, the coordinator's live causal EWMA IOC arrival latency
///    has been measured and is `<= max_observed_arrival_ms` (failing closed to passive `A` when
///    unmeasured or when venue latency drifts past the empirical ~250 ms phase transition).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PassiveExitFeeScaledIocConfig {
    /// Minimum L2-VWAP crossing exit edge floor in bps (`[0.0, 200.0]`, e.g. `1.0`).
    pub min_edge_bp: f64,
    /// Multiplier on `(first_leg.taker_fee_bps - first_leg.maker_fee_bps).max(0.0)`
    /// (`[0.0, 20.0]`, e.g. `1.67`).
    pub fee_gap_mult: f64,
    /// Optional causal execution arrival-latency ceiling in ms (`[10, 5000]`, e.g. `Some(250)`).
    /// `None` disables the latency gate; when `Some`, unmeasured or excessive latency fails closed
    /// back to passive `PostOnly` waiting.
    #[serde(default)]
    pub max_observed_arrival_ms: Option<u64>,
}

impl PassiveExitFeeScaledIocConfig {
    pub fn validate(self) -> Result<()> {
        ensure!(
            self.min_edge_bp.is_finite() && (0.0..=200.0).contains(&self.min_edge_bp),
            "passive_exit_rth_fee_scaled_ioc.min_edge_bp must be finite and in [0, 200]"
        );
        ensure!(
            self.fee_gap_mult.is_finite() && (0.0..=20.0).contains(&self.fee_gap_mult),
            "passive_exit_rth_fee_scaled_ioc.fee_gap_mult must be finite and in [0, 20]"
        );
        if let Some(max_ms) = self.max_observed_arrival_ms {
            ensure!(
                (10..=5_000).contains(&max_ms),
                "passive_exit_rth_fee_scaled_ioc.max_observed_arrival_ms must be in [10, 5000]"
            );
        }
        Ok(())
    }

    #[must_use]
    pub fn effective_hurdle_bp(self, first_leg_fee_gap_bp: f64) -> f64 {
        let gap = if first_leg_fee_gap_bp.is_finite() {
            first_leg_fee_gap_bp.max(0.0)
        } else {
            0.0
        };
        self.min_edge_bp.max(self.fee_gap_mult * gap)
    }

    /// Fail-closed check against live causal EWMA IOC arrival latency.
    #[must_use]
    pub fn allows_arrival_latency(self, observed_arrival_ms: Option<f64>) -> bool {
        let Some(max_ms) = self.max_observed_arrival_ms else {
            return true;
        };
        observed_arrival_ms.is_some_and(|ms| ms.is_finite() && ms >= 0.0 && ms <= max_ms as f64)
    }
}

/// Strictly causal EWMA tracker (`alpha = 0.25`) for live IOC execution arrival latency (ms).
#[derive(Debug, Clone, Copy, Default)]
pub struct ArrivalLatencyEwma {
    ewma_ms: Option<f64>,
    samples: u64,
}

impl ArrivalLatencyEwma {
    const ALPHA: f64 = 0.25;

    pub fn record(&mut self, sample_ms: f64) {
        if !sample_ms.is_finite() || sample_ms < 0.0 {
            return;
        }
        self.ewma_ms = Some(match self.ewma_ms {
            None => sample_ms,
            Some(prev) => Self::ALPHA * sample_ms + (1.0 - Self::ALPHA) * prev,
        });
        self.samples = self.samples.saturating_add(1);
    }

    #[must_use]
    pub fn ewma_ms(self) -> Option<f64> {
        self.ewma_ms
    }

    #[must_use]
    pub fn samples(self) -> u64 {
        self.samples
    }
}

/// Strictly causal per-leg estimated one-way IOC arrival tracker (`0.5 * single_order_rtt_ms`).
///
/// Fails closed (`effective_pair_arrival_ms() == None`) until BOTH legs have recorded at least
/// one venue-acknowledged IOC sample, then reports the bottleneck (`max`) leg so cross-venue
/// latency asymmetry (e.g. fast Hyperliquid vs slower Arcus) can never mask tail drift.
#[derive(Debug, Clone, Copy, Default)]
pub struct PairArrivalLatencyTracker {
    by_leg: [ArrivalLatencyEwma; 2],
}

impl PairArrivalLatencyTracker {
    const fn idx(leg: crate::runtime::venue_port::LegRole) -> usize {
        match leg {
            crate::runtime::venue_port::LegRole::Primary => 0,
            crate::runtime::venue_port::LegRole::Hedge => 1,
        }
    }

    pub fn record_rtt_ms(&mut self, leg: crate::runtime::venue_port::LegRole, rtt_ms: f64) {
        if rtt_ms.is_finite() && rtt_ms >= 0.0 {
            self.by_leg[Self::idx(leg)].record(0.5 * rtt_ms);
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn ewma_ms_for_leg(self, leg: crate::runtime::venue_port::LegRole) -> Option<f64> {
        self.by_leg[Self::idx(leg)].ewma_ms()
    }

    #[cfg(test)]
    #[must_use]
    pub fn samples_for_leg(self, leg: crate::runtime::venue_port::LegRole) -> u64 {
        self.by_leg[Self::idx(leg)].samples()
    }

    #[must_use]
    pub fn effective_pair_arrival_ms(self) -> Option<f64> {
        match (self.by_leg[0].ewma_ms(), self.by_leg[1].ewma_ms()) {
            (Some(p), Some(h)) => Some(p.max(h)),
            _ => None,
        }
    }

    #[must_use]
    pub fn total_samples(self) -> u64 {
        self.by_leg[0]
            .samples()
            .saturating_add(self.by_leg[1].samples())
    }
}

/// Only venue-acknowledged IOC terminal outcomes contribute to execution arrival latency
/// (excludes `PostOnly`, pre-match/WAF `Rejected` with no `exchange_order_id`, `UncertainTimeout`, and `Resting`).
#[must_use]
pub(crate) fn is_ioc_arrival_result(res: &crate::runtime::venue_port::VenueOrderResult) -> bool {
    matches!(
        res.status,
        crate::runtime::venue_port::VenueOrderStatus::Filled
            | crate::runtime::venue_port::VenueOrderStatus::PartialFill
    ) || (res.status == crate::runtime::venue_port::VenueOrderStatus::Rejected
        && res.exchange_order_id.is_some())
}

impl super::PairBasisConfig {
    #[must_use]
    pub fn is_equity_pair(&self) -> bool {
        self.primary.asset_class.eq_ignore_ascii_case("equity")
            && self.hedge.asset_class.eq_ignore_ascii_case("equity")
    }

    #[must_use]
    pub fn session_regime_at(&self, now_ms: u64) -> crate::strategy::kalman_basis::SessionRegime {
        crate::strategy::rwa_calendar::live_pair_session_regime_at(now_ms, self.is_equity_pair())
    }

    /// Unified effective max hold horizon (ms), honoring `kalman_basis.max_hold_ms_cap` when set.
    #[must_use]
    pub fn effective_max_hold_ms(&self) -> u64 {
        self.max_hold_ms
            .min(self.kalman_basis.map_or(u64::MAX, |k| k.max_hold_ms_cap))
    }

    #[must_use]
    pub fn max_effective_slippage_bps(&self) -> f64 {
        match self.session_bands {
            Some(b) if b.enabled => self
                .slippage_bps
                .max(b.us_rth.slippage_bps)
                .max(b.non_rth.slippage_bps),
            _ => self.slippage_bps,
        }
    }

    #[must_use]
    pub fn effective_slippage_bps_for_regime(
        &self,
        regime: crate::strategy::kalman_basis::SessionRegime,
    ) -> f64 {
        match self.session_bands {
            Some(b) if b.enabled => b.active_band(regime).slippage_bps,
            _ => self.slippage_bps,
        }
    }

    #[must_use]
    pub fn effective_entry_bp_for_regime(
        &self,
        regime: crate::strategy::kalman_basis::SessionRegime,
    ) -> f64 {
        match self.session_bands {
            Some(b) if b.enabled => b.active_band(regime).entry_bp,
            _ => self.entry_bp,
        }
    }

    #[must_use]
    pub fn effective_max_entry_bp_for_regime(
        &self,
        regime: crate::strategy::kalman_basis::SessionRegime,
    ) -> f64 {
        match self.session_bands {
            Some(b) if b.enabled => b.active_band(regime).max_entry_bp,
            _ => self.max_entry_bp,
        }
    }

    #[must_use]
    pub fn effective_band_exit_bp_for_regime(
        &self,
        regime: crate::strategy::kalman_basis::SessionRegime,
    ) -> f64 {
        match self.session_bands {
            Some(b) if b.enabled => b.active_band(regime).exit_bp,
            _ => self.exit_bp,
        }
    }

    /// Compute the effective exit hurdle (bps) for `hold_ms` under `regime`, composing active
    /// `session_bands` exit hurdle, `exit_taper_*`, and `kalman_basis.max_hold_ms_cap`.
    #[must_use]
    pub fn effective_exit_bp_for_regime(
        &self,
        hold_ms: u64,
        regime: crate::strategy::kalman_basis::SessionRegime,
    ) -> f64 {
        let base_exit = self.effective_band_exit_bp_for_regime(regime);
        let (Some(start_ms), Some(floor_bp)) = (self.exit_taper_start_ms, self.exit_taper_floor_bp)
        else {
            return base_exit;
        };
        if !floor_bp.is_finite() || hold_ms <= start_ms {
            return base_exit;
        }
        let eff_floor = floor_bp.min(base_exit);
        let eff_max = self.effective_max_hold_ms();
        if eff_max <= start_ms {
            return eff_floor;
        }
        let span = (eff_max - start_ms).max(1) as f64;
        let frac = ((hold_ms - start_ms) as f64 / span).clamp(0.0, 1.0);
        base_exit + frac * (eff_floor - base_exit)
    }
}

/// Pure zero-alloc preview of whether Tick `T`'s books clear `BasisCoreEngine`'s Kalman entry
/// filter without mutating filter state, preserving exact unchanged-BBO & same-ms-conflict parity
/// with `BasisCoreEngine::on_books_with_context`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub(crate) fn preview_kalman_entry_allowed_for_books(
    core: &crate::strategy::basis_core::BasisCoreEngine,
    now_ms: u64,
    eval_p: &crate::strategy::basis_core::NormalizedLegBook,
    h_book: &crate::strategy::basis_core::NormalizedLegBook,
    basis_bps: f64,
    combined_spread_bps: f64,
    regime: crate::strategy::kalman_basis::SessionRegime,
    dir_primary_buy: bool,
) -> bool {
    let Some(k) = core.kalman_filter() else {
        return true;
    };
    let obs = (
        (eval_p.source_ms, eval_p.bid_px, eval_p.ask_px),
        (h_book.source_ms, h_book.bid_px, h_book.ask_px),
        regime,
    );
    if core.last_kalman_obs() == Some(obs) {
        let Some(prev_snap) = core.last_kalman_snapshot() else {
            return false;
        };
        let cfg = k.config();
        let disloc = prev_snap.dislocation_bps;
        let abs_d = disloc.abs();
        return prev_snap.valid_observation
            && prev_snap.stationarity
                == crate::strategy::kalman_basis::StationarityStatus::Stationary
            && disloc.is_finite()
            && abs_d >= cfg.min_dislocation_bps
            && abs_d <= cfg.max_dislocation_bps
            && ((dir_primary_buy && disloc < 0.0) || (!dir_primary_buy && disloc > 0.0));
    }
    if core.last_kalman_obs().is_some_and(|(lp, lh, _)| {
        (lp.0 == eval_p.source_ms && (lp.1 != eval_p.bid_px || lp.2 != eval_p.ask_px))
            || (lh.0 == h_book.source_ms && (lh.1 != h_book.bid_px || lh.2 != h_book.ask_px))
    }) {
        return false;
    }
    preview_kalman_entry_allowed(
        core,
        now_ms,
        basis_bps,
        combined_spread_bps,
        regime,
        dir_primary_buy,
    )
}

/// Pure zero-alloc preview of whether Tick `T`'s fresh mid-basis clears `BasisCoreEngine`'s
/// Kalman entry filter without mutating filter state (eliminates 1-tick ranking lag).
#[must_use]
pub(crate) fn preview_kalman_entry_allowed(
    core: &crate::strategy::basis_core::BasisCoreEngine,
    now_ms: u64,
    basis_bps: f64,
    combined_spread_bps: f64,
    regime: crate::strategy::kalman_basis::SessionRegime,
    dir_primary_buy: bool,
) -> bool {
    let Some(k) = core.kalman_filter() else {
        return true;
    };
    let Some(prev_snap) = core.last_kalman_snapshot() else {
        return false;
    };
    if !prev_snap.valid_observation
        || prev_snap.stationarity != crate::strategy::kalman_basis::StationarityStatus::Stationary
    {
        return false;
    }
    let Some(prev_ms) = k.last_ms() else {
        return false;
    };
    let cfg = k.config();
    if !k.is_initialized()
        || k.current_regime() != Some(regime)
        || now_ms < prev_ms
        || now_ms - prev_ms > cfg.max_gap_ms
        || !basis_bps.is_finite()
        || !combined_spread_bps.is_finite()
        || combined_spread_bps < 0.0
    {
        return false;
    }
    let obs_r = cfg.r_base_bps2 + cfg.spread_r_coeff * combined_spread_bps * combined_spread_bps;
    let p_pred = k.variance_p() + cfg.q_per_sec * ((now_ms - prev_ms) as f64 / 1000.0);
    let denom = p_pred + obs_r;
    if !obs_r.is_finite()
        || obs_r <= 0.0
        || !p_pred.is_finite()
        || !denom.is_finite()
        || denom <= 0.0
    {
        return false;
    }
    let k_gain = (p_pred / denom).clamp(0.0, 1.0);
    let disloc = basis_bps - (k.alpha_bps() + k_gain * (basis_bps - k.alpha_bps()));
    let abs_d = disloc.abs();
    disloc.is_finite()
        && abs_d >= cfg.min_dislocation_bps
        && abs_d <= cfg.max_dislocation_bps
        && ((dir_primary_buy && disloc < 0.0) || (!dir_primary_buy && disloc > 0.0))
}

impl Default for Leg2LiquidityGuardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_coverage_ratio: default_leg2_min_coverage_ratio(),
            l1_only_min_coverage_ratio: default_leg2_l1_only_min_coverage_ratio(),
            require_l2_depth: false,
            max_leg2_book_age_ms: 0,
            rth_open_blackout_ms: 0,
            jump_window_ms: default_leg2_jump_window_ms(),
            max_leg2_abs_move_bps: 0.0,
        }
    }
}

/// Partial per-slot override for [`Leg2LiquidityGuardConfig`].
///
/// Only fields explicitly specified in a slot override replace the inherited `[base]` values,
/// preventing a partial slot tweak (e.g., `min_coverage_ratio = 2.5`) from silently disabling
/// `enabled` or zeroing out `max_leg2_book_age_ms` / `rth_open_blackout_ms`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Leg2LiquidityGuardOverride {
    pub enabled: Option<bool>,
    pub min_coverage_ratio: Option<f64>,
    pub l1_only_min_coverage_ratio: Option<f64>,
    pub require_l2_depth: Option<bool>,
    pub max_leg2_book_age_ms: Option<u64>,
    pub rth_open_blackout_ms: Option<u64>,
    pub jump_window_ms: Option<u64>,
    pub max_leg2_abs_move_bps: Option<f64>,
}

impl Leg2LiquidityGuardConfig {
    /// Merge explicitly specified fields from `ov` onto `self`, preserving all omitted base fields.
    #[must_use]
    pub fn apply_override(&self, ov: &Leg2LiquidityGuardOverride) -> Self {
        let mut out = *self;
        if let Some(v) = ov.enabled {
            out.enabled = v;
        }
        if let Some(v) = ov.min_coverage_ratio {
            out.min_coverage_ratio = v;
        }
        if let Some(v) = ov.l1_only_min_coverage_ratio {
            out.l1_only_min_coverage_ratio = v;
        }
        if let Some(v) = ov.require_l2_depth {
            out.require_l2_depth = v;
        }
        if let Some(v) = ov.max_leg2_book_age_ms {
            out.max_leg2_book_age_ms = v;
        }
        if let Some(v) = ov.rth_open_blackout_ms {
            out.rth_open_blackout_ms = v;
        }
        if let Some(v) = ov.jump_window_ms {
            out.jump_window_ms = v;
        }
        if let Some(v) = ov.max_leg2_abs_move_bps {
            out.max_leg2_abs_move_bps = v;
        }
        out
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.min_coverage_ratio.is_finite() && (1.0..=50.0).contains(&self.min_coverage_ratio),
            "leg2_liquidity_guard.min_coverage_ratio must be finite and in [1.0, 50.0]"
        );
        ensure!(
            self.l1_only_min_coverage_ratio.is_finite()
                && (self.l1_only_min_coverage_ratio == 0.0
                    || (self.min_coverage_ratio..=50.0).contains(&self.l1_only_min_coverage_ratio)),
            "leg2_liquidity_guard.l1_only_min_coverage_ratio must be 0.0 or in [min_coverage_ratio, 50.0]"
        );
        ensure!(
            self.rth_open_blackout_ms <= MAX_RTH_OPEN_BLACKOUT_MS,
            "leg2_liquidity_guard.rth_open_blackout_ms must be <= {MAX_RTH_OPEN_BLACKOUT_MS}"
        );
        ensure!(
            self.jump_window_ms <= MAX_LEG2_JUMP_WINDOW_MS,
            "leg2_liquidity_guard.jump_window_ms must be <= {MAX_LEG2_JUMP_WINDOW_MS}"
        );
        ensure!(
            self.max_leg2_abs_move_bps.is_finite() && self.max_leg2_abs_move_bps >= 0.0,
            "leg2_liquidity_guard.max_leg2_abs_move_bps must be finite and >= 0"
        );
        ensure!(
            self.max_leg2_abs_move_bps == 0.0 || self.jump_window_ms > 0,
            "leg2_liquidity_guard.jump_window_ms must be > 0 when max_leg2_abs_move_bps > 0"
        );
        Ok(())
    }

    /// Resolve the effective required coverage multiple for `second_levels` displayed on Leg-2.
    /// Returns `None` when `require_l2_depth` rejects an L1-only (`<= 1` level) Leg-2 book.
    #[must_use]
    pub fn effective_coverage_ratio(&self, second_levels: usize) -> Option<f64> {
        if !self.enabled {
            return Some(1.0);
        }
        if second_levels <= 1 {
            if self.require_l2_depth {
                return None;
            }
            let ratio = if self.l1_only_min_coverage_ratio > 0.0 {
                self.l1_only_min_coverage_ratio
            } else {
                self.min_coverage_ratio
            };
            return Some(ratio.max(self.min_coverage_ratio));
        }
        Some(self.min_coverage_ratio)
    }
}

/// Returns `true` when `now_ms` falls inside `[09:30:00 ET, 09:30:00 ET + blackout_ms)` on an
/// actual NYSE/Nasdaq equity trading day (holidays and weekends return `false`).
#[must_use]
pub fn is_in_rth_open_blackout(now_ms: u64, blackout_ms: u64) -> bool {
    is_in_nyse_rth_open_guard(now_ms, 0, blackout_ms)
}

/// Fail-closed entry-only freshness check for the actual sequential Leg-2 book.
///
/// Uses quote-order-validated `eff_receipt_ms` (never extended by same-source duplicates) and
/// `source_ms` bounded by `max_venue_clock_skew_ms`.
#[must_use]
pub(crate) fn leg2_entry_staleness_block(
    guard: &Leg2LiquidityGuardConfig,
    now_ms: u64,
    eff_receipt_ms: u64,
    source_ms: u64,
    max_venue_clock_skew_ms: u64,
) -> Option<&'static str> {
    if !guard.enabled || guard.max_leg2_book_age_ms == 0 {
        return None;
    }
    if now_ms == 0
        || eff_receipt_ms == 0
        || eff_receipt_ms > now_ms
        || source_ms == 0
        || now_ms.saturating_sub(eff_receipt_ms) > guard.max_leg2_book_age_ms
        || now_ms.saturating_sub(source_ms)
            > guard
                .max_leg2_book_age_ms
                .saturating_add(max_venue_clock_skew_ms)
    {
        return Some("stale_leg2_entry_book");
    }
    None
}

/// Re-validate entry-only Leg-2 time-sensitive gates (`rth_open_blackout_ms` and
/// `max_leg2_book_age_ms`) at pre-dispatch and post-intent timestamps before sending Leg-1.
#[must_use]
pub(crate) fn leg2_entry_revalidation_block(
    cfg: &super::PairBasisConfig,
    now_ms: u64,
    second_eff_receipt_ms: u64,
    second_source_ms: u64,
) -> Option<&'static str> {
    let guard = &cfg.leg2_liquidity_guard;
    if !guard.enabled {
        return None;
    }
    let is_equity_pair = cfg.primary.asset_class.eq_ignore_ascii_case("equity")
        || cfg.hedge.asset_class.eq_ignore_ascii_case("equity");
    if is_equity_pair && is_in_rth_open_blackout(now_ms, guard.rth_open_blackout_ms) {
        return Some("rth_open_blackout");
    }
    leg2_entry_staleness_block(
        guard,
        now_ms,
        second_eff_receipt_ms,
        second_source_ms,
        cfg.max_venue_clock_skew_ms,
    )
}

/// Returns `true` when `reason` is an entry block emitted by [`Leg2LiquidityGuardConfig`].
#[must_use]
pub(crate) fn is_leg2_guard_block_reason(reason: &str) -> bool {
    matches!(
        reason,
        "thin_leg2_entry_book"
            | "stale_leg2_entry_book"
            | "leg2_l1_only_blocked"
            | "rth_open_blackout"
            | "leg2_jump_velocity"
    )
}

/// Trailing causal peak-to-trough mid-price envelope for Leg-2 jump-velocity gating.
#[derive(Debug, Default)]
pub(crate) struct Leg2MidJumpTracker {
    samples: VecDeque<(u64, f64)>,
}

impl Leg2MidJumpTracker {
    pub(crate) fn record(&mut self, now_ms: u64, mid: f64, window_ms: u64) {
        if window_ms == 0 || now_ms == 0 || !mid.is_finite() || mid <= 0.0 {
            return;
        }
        let cutoff = now_ms.saturating_sub(window_ms);
        while let Some(&(ts, _)) = self.samples.front() {
            if ts < cutoff {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        if self.samples.back().is_some_and(|&(ts, _)| ts > now_ms) {
            self.samples.clear();
        }
        let (mut lo, mut hi) = (mid, mid);
        while self.samples.back().is_some_and(|&(t, _)| t == now_ms) {
            if let Some((_, prev)) = self.samples.pop_back() {
                lo = lo.min(prev);
                hi = hi.max(prev);
            }
        }
        self.samples.push_back((now_ms, lo));
        if hi > lo {
            self.samples.push_back((now_ms, hi));
        }
    }

    #[must_use]
    pub(crate) fn exceeds_bps(&self, now_ms: u64, window_ms: u64, max_move_bps: f64) -> bool {
        if window_ms == 0 || !max_move_bps.is_finite() || max_move_bps <= 0.0 {
            return false;
        }
        let cutoff = now_ms.saturating_sub(window_ms);
        let mut lo = f64::INFINITY;
        let mut hi = 0.0_f64;
        let mut count = 0usize;
        for &(ts, v) in &self.samples {
            if ts >= cutoff && ts <= now_ms && v.is_finite() && v > 0.0 {
                lo = lo.min(v);
                hi = hi.max(v);
                count += 1;
            }
        }
        if count < 2 || !lo.is_finite() || lo <= 0.0 || hi <= lo {
            return false;
        }
        (hi / lo).ln().abs() * 1e4 > max_move_bps
    }

    /// Return `((min_ts, min_mid), (max_ts, max_mid))` inside `[now_ms - window_ms, now_ms]`,
    /// preserving the most recent timestamp achieving each extremum for pre-dispatch checks.
    #[must_use]
    pub(crate) fn window_extrema(
        &self,
        now_ms: u64,
        window_ms: u64,
    ) -> Option<((u64, f64), (u64, f64))> {
        if window_ms == 0 || now_ms == 0 {
            return None;
        }
        let cutoff = now_ms.saturating_sub(window_ms);
        let mut min_pt: Option<(u64, f64)> = None;
        let mut max_pt: Option<(u64, f64)> = None;
        for &(ts, v) in &self.samples {
            if ts < cutoff || ts > now_ms || !v.is_finite() || v <= 0.0 {
                continue;
            }
            if min_pt.is_none_or(|(prev_ts, prev_v)| v < prev_v || (v == prev_v && ts >= prev_ts)) {
                min_pt = Some((ts, v));
            }
            if max_pt.is_none_or(|(prev_ts, prev_v)| v > prev_v || (v == prev_v && ts >= prev_ts)) {
                max_pt = Some((ts, v));
            }
        }
        min_pt.zip(max_pt)
    }
}
