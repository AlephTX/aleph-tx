//! Shared opt-in saturated-cap open-position opportunity-cost rotation policy (`Milestone 22A`)
//! for live/shadow `PairBasisPortfolio` and dual-kernel `research-replay`.
//!
//! When portfolio gross-notional caps or shared per-venue leverage/margin caps are saturated and
//! block an actionable flat challenger, allows a balanced open incumbent that has satisfied its
//! minimum hold dwell time to proactively unwind and release headroom iff the size-adjusted net
//! opportunity-cost gain clears `min_net_rotation_gain_bps` and the incumbent's executable L1/L2
//! close edge clears `exit_edge_floor_bps`.
//!
//! Zero network I/O, zero `.unwrap()`/`.expect()`, and 100% bit-identical to legacy behavior
//! whenever `CapRotationConfig::enabled` is `false` (default).

use crate::strategy::basis_core::{
    BasisLegConstraints, NormalizedLegBook, exit_sizing::l2::pair_crossing_vwap_edge_bps,
    shared_step_lcm,
};
use anyhow::{Result, ensure};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

#[path = "basis_rotation_attribution.rs"]
pub mod attribution;
#[path = "basis_rotation_cosize.rs"]
mod cosize;
#[path = "basis_rotation_pair.rs"]
mod pair;
pub(crate) use attribution::{
    ChallengerCaptureFill, PendingChallengerCapture, RotationAttributionAccumulator, RotationEvent,
};
pub use attribution::{RotationAttributionSummary, RotationPairAttribution};
pub(crate) use pair::PairReleaseHurdle;

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_one(v: &usize) -> bool {
    *v == 1
}

fn default_max_incumbents_per_rotation() -> usize {
    1
}

fn default_true() -> bool {
    true
}

fn default_min_hold_dwell_ms() -> u64 {
    60_000
}

fn default_min_net_rotation_gain_bps() -> f64 {
    5.0
}

fn default_exit_edge_floor_bps() -> f64 {
    -10.0
}

fn default_cooldown_ms() -> u64 {
    60_000
}

/// Opt-in saturated-cap open-position opportunity-cost rotation configuration.
///
/// Defaults keep `enabled = false` and skip serialization when default so existing live, shadow,
/// and replay configurations remain 100% bit-identical.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CapRotationConfig {
    /// Enable saturated-cap open-position rotation. Default `false`.
    pub enabled: bool,
    /// Minimum dwell time (`ms`, default `60_000`) an open balanced position must be held before
    /// becoming eligible for opportunity-cost rotation (prevents churn).
    #[serde(default = "default_min_hold_dwell_ms")]
    pub min_hold_dwell_ms: u64,
    /// Minimum size-adjusted net rotation gain (`bps`, default `5.0`, must be `> 0` when enabled)
    /// required over the incumbent's early-exit basis sacrifice plus carry.
    #[serde(default = "default_min_net_rotation_gain_bps")]
    pub min_net_rotation_gain_bps: f64,
    /// Hard minimum executable close edge (`bps`, default `-10.0`) at both L1 touch and L2 VWAP
    /// below which an open incumbent will NOT rotate out (protects against blown-out spreads).
    #[serde(default = "default_exit_edge_floor_bps")]
    pub exit_edge_floor_bps: f64,
    /// Optional ceiling (`bps`) on the incumbent's funding carry over the evaluation horizon so
    /// strong positive-carry incumbents can be strictly shielded from rotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_incumbent_carry_bps: Option<f64>,
    /// Portfolio-wide minimum cooldown (`ms`, default `60_000`) between rotation triggers, also
    /// applied as a per-slot re-entry cooldown on the rotated-out incumbent to prevent churn.
    #[serde(default = "default_cooldown_ms")]
    pub cooldown_ms: u64,
    /// When `true` (default), bypass passive Post-Only exit resting on a rotation unwind so
    /// capital and venue headroom are released immediately via IOC under full `ExitGuard` + FX
    /// trust revalidation.
    #[serde(default = "default_true")]
    pub force_ioc: bool,
    /// When `true` (default `false`), allow multi-clip incumbents (`open_notional_usd > clip_usd`)
    /// to unwind only the minimal stub-safe tranche needed to unlock the challenger instead of
    /// flattening the entire position.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_partial_tranche: bool,
    /// When `true` (default `false`), allow cap rotation to cancel-and-IOC preempt a balanced
    /// incumbent currently resting in a voluntary passive exit once it clears `min_hold_dwell_ms`
    /// and `target_exit_bp` (requires `force_ioc = true`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub preempt_resting_passive_exit: bool,
    /// When `true` (default `false`, requires `allow_partial_tranche = true` when enabled),
    /// if a multi-clip incumbent's L2 depth breaches `exit_edge_floor_bps` or
    /// `min_net_rotation_gain_bps` at the challenger's full clip, co-size the largest stub-safe
    /// partial tranche clearing both bounds while unlocking a downsized challenger clip
    /// `>= min_executable_notional_usd` (`Milestone 24A`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_downsized_challenger: bool,
    /// Maximum number of balanced open incumbents allowed to unwind together to fund one
    /// high-edge cap-blocked challenger (`1` = default single-incumbent behavior; `2` = opt-in
    /// bounded two-incumbent split-release fallback when no single incumbent suffices,
    /// `Milestone 26A`).
    #[serde(
        default = "default_max_incumbents_per_rotation",
        skip_serializing_if = "is_one"
    )]
    pub max_incumbents_per_rotation: usize,
}

impl Default for CapRotationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_hold_dwell_ms: default_min_hold_dwell_ms(),
            min_net_rotation_gain_bps: default_min_net_rotation_gain_bps(),
            exit_edge_floor_bps: default_exit_edge_floor_bps(),
            max_incumbent_carry_bps: None,
            cooldown_ms: default_cooldown_ms(),
            force_ioc: default_true(),
            allow_partial_tranche: false,
            preempt_resting_passive_exit: false,
            allow_downsized_challenger: false,
            max_incumbents_per_rotation: default_max_incumbents_per_rotation(),
        }
    }
}

impl CapRotationConfig {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.min_hold_dwell_ms <= 86_400_000,
            "cap_rotation.min_hold_dwell_ms must be <= 86_400_000 ms"
        );
        ensure!(
            self.min_net_rotation_gain_bps.is_finite()
                && (0.0..=500.0).contains(&self.min_net_rotation_gain_bps),
            "cap_rotation.min_net_rotation_gain_bps must be finite and in [0, 500]"
        );
        ensure!(
            self.exit_edge_floor_bps.is_finite()
                && (-500.0..=500.0).contains(&self.exit_edge_floor_bps),
            "cap_rotation.exit_edge_floor_bps must be finite and in [-500, 500]"
        );
        if let Some(max_carry) = self.max_incumbent_carry_bps {
            ensure!(
                max_carry.is_finite() && (-500.0..=500.0).contains(&max_carry),
                "cap_rotation.max_incumbent_carry_bps must be finite and in [-500, 500]"
            );
        }
        ensure!(
            self.cooldown_ms <= 86_400_000,
            "cap_rotation.cooldown_ms must be <= 86_400_000 ms"
        );
        ensure!(
            (1..=2).contains(&self.max_incumbents_per_rotation),
            "cap_rotation.max_incumbents_per_rotation must be in 1..=2"
        );
        if self.enabled {
            ensure!(
                self.min_net_rotation_gain_bps > 0.0,
                "cap_rotation.min_net_rotation_gain_bps must be > 0 when enabled"
            );
            if self.preempt_resting_passive_exit {
                ensure!(
                    self.force_ioc,
                    "cap_rotation.preempt_resting_passive_exit requires force_ioc = true"
                );
            }
            if self.allow_downsized_challenger {
                ensure!(
                    self.allow_partial_tranche,
                    "cap_rotation.allow_downsized_challenger requires allow_partial_tranche = true"
                );
            }
        }
        Ok(())
    }
}

/// Voluntary exit override propagated from portfolio rotation controllers into `BasisCoreEngine`
/// and passive-exit preemption guards (`Milestone 22A + 23A + 23B`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RotationExitOverride {
    pub target_exit_bp: f64,
    pub force_ioc: bool,
    /// Optional partial-tranche cap (`Some(qty)`) for multi-clip incumbents (`Pillar 23A`).
    /// Ignored on `timed_out`, `forced_residual_exit`, natural convergence, and imminent-funding exits.
    pub max_close_qty: Option<Decimal>,
}

/// Quantization and stub-safety bounds for partial-tranche incumbent ladder rotation (`Pillar 23A`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RotationIncumbentPartialSpec {
    pub(crate) close_qty: Decimal,
    pub(crate) shared_step: Decimal,
    pub(crate) min_partial_qty: Decimal,
    pub(crate) min_remaining_qty: Decimal,
    pub(crate) dust_qty: Decimal,
}

/// Build stub-safe partial-tranche quantization bounds from leg constraints and normalized books.
#[must_use]
pub(crate) fn build_incumbent_partial_spec(
    constraints: &BasisLegConstraints,
    close_qty: Decimal,
    dust_qty: Decimal,
    eval_primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    pos_sign: i8,
) -> Option<RotationIncumbentPartialSpec> {
    if pos_sign == 0 || close_qty <= dust_qty {
        return None;
    }
    let shared_step =
        shared_step_lcm(constraints.primary_step_size, constraints.hedge_step_size).ok()?;
    if shared_step <= Decimal::ZERO {
        return None;
    }
    let (p_touch, h_touch) = if pos_sign < 0 {
        (eval_primary.ask_px, hedge.bid_px)
    } else {
        (eval_primary.bid_px, hedge.ask_px)
    };
    let p_px = eval_primary.bid_px.min(p_touch).to_f64()?;
    let h_px = hedge.bid_px.min(h_touch).to_f64()?;
    if !(p_px.is_finite() && h_px.is_finite() && p_px > 0.0 && h_px > 0.0) {
        return None;
    }
    let ntl_min_qty = |min_usd: f64, px: f64| -> Decimal {
        if !min_usd.is_finite() || min_usd <= 0.0 {
            return Decimal::ZERO;
        }
        Decimal::from_f64_retain(min_usd / px)
            .map_or(Decimal::MAX, |raw| ceil_to_shared_step(raw, shared_step))
    };
    let p_min_partial = constraints.primary_min_order_size.max(ntl_min_qty(
        constraints.primary_min_order_notional_usd,
        p_px,
    ));
    let h_min_partial = constraints
        .hedge_min_order_size
        .max(ntl_min_qty(constraints.hedge_min_order_notional_usd, h_px));
    let min_partial_qty = ceil_to_shared_step(p_min_partial.max(h_min_partial), shared_step);
    let p_rem_size = if constraints.primary_full_close_min_size_exempt {
        constraints.primary_step_size
    } else {
        constraints.primary_min_order_size
    };
    let h_rem_size = if constraints.hedge_full_close_min_size_exempt {
        constraints.hedge_step_size
    } else {
        constraints.hedge_min_order_size
    };
    let min_remaining_qty = ceil_to_shared_step(
        p_rem_size
            .max(h_rem_size)
            .max(ntl_min_qty(
                constraints.primary_min_order_notional_usd,
                p_px,
            ))
            .max(ntl_min_qty(constraints.hedge_min_order_notional_usd, h_px)),
        shared_step,
    );
    Some(RotationIncumbentPartialSpec {
        close_qty,
        shared_step,
        min_partial_qty,
        min_remaining_qty,
        dust_qty,
    })
}

fn ceil_to_shared_step(raw_qty: Decimal, shared_step: Decimal) -> Decimal {
    if raw_qty <= Decimal::ZERO || shared_step <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let units = (raw_qty / shared_step)
        .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
        .max(Decimal::ONE);
    (units * shared_step).normalize()
}

/// Snapshot of an eligible balanced open incumbent evaluated for opportunity-cost rotation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RotationIncumbentCandidate {
    pub(crate) slot_idx: usize,
    /// Current one-side open notional (`USD > 0`).
    pub(crate) open_notional_usd: f64,
    /// Holding time elapsed since `entry_open_ms` (`ms`).
    pub(crate) hold_ms: u64,
    /// Active voluntary exit hurdle (`bps`, including `session_bands` and `funding_exit_adj_bp`).
    pub(crate) eff_voluntary_exit_bp: f64,
    /// Current L1 touch close edge (`bps`).
    pub(crate) close_l1_edge_bp: f64,
    /// Current L2 crossing-VWAP close edge across the full closable clip (`bps`), or `None` when
    /// visible L2 depth within `slippage_bps` cannot cover the full multi-clip position (still
    /// eligible for partial-tranche unwinding when `allow_partial_tranche == true`).
    pub(crate) close_l2_vwap_edge_bp: Option<f64>,
    /// Signed expected funding carry (`bps`) for holding this incumbent's direction (`pos_sign`).
    pub(crate) incumbent_carry_bps: f64,
    /// Optional partial-tranche bounds (`Some` when `allow_partial_tranche == true`).
    pub(crate) partial: Option<RotationIncumbentPartialSpec>,
}

/// Snapshot of a currently cap-blocked actionable flat challenger evaluated for rotation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RotationChallengerCandidate {
    pub(crate) slot_idx: usize,
    /// Carry-adjusted executable L2 net entry edge (`bps > 0`, after 4-leg RT fees & spread).
    pub(crate) net_edge_bp: f64,
    /// Conservative exit-hurdle floor (`eff_band_exit_bp.min(0.0)`, `<= 0.0`) so negative exit
    /// targets are penalized while positive exit targets are not double-counted.
    pub(crate) expected_exit_bp_floor: f64,
    /// Desired one-side executable clip notional (`USD > 0`).
    pub(crate) requested_notional_usd: f64,
    /// Minimum executable one-side clip notional (`USD > 0`, `<= requested_notional_usd`).
    pub(crate) min_executable_notional_usd: f64,
}

/// Executable challenger allocation unlocked by releasing a candidate incumbent tranche (`M24A`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct UnlockedChallengerAllocation {
    /// Exact quantized executable one-side challenger notional (`USD > 0`).
    pub(crate) executable_notional_usd: f64,
    /// Carry-adjusted executable L2 net entry edge (`bps > 0`) at `executable_notional_usd`.
    pub(crate) net_edge_bp: f64,
}

/// Selected single-winner rotation decision for the current tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RotationDecision {
    pub(crate) incumbent_slot_idx: usize,
    pub(crate) challenger_slot_idx: usize,
    /// Exact voluntary exit hurdle (`bps`) enforcing both `exit_edge_floor_bps` and
    /// `min_net_rotation_gain_bps` through `BasisCoreEngine::last_eff_exit_bp` and `ExitGuard`.
    pub(crate) target_exit_bp: f64,
    pub(crate) net_rotation_gain_bps: f64,
    pub(crate) force_ioc: bool,
    /// Optional partial-tranche cap (`Some(qty)`) when `allow_partial_tranche` selects a strict
    /// subset of the incumbent's open quantity; `None` for full unwind.
    pub(crate) max_close_qty: Option<Decimal>,
    /// Incumbent's active voluntary exit hurdle (`bps`) prior to rotation override (`M24B`).
    pub(crate) eff_voluntary_exit_bp: f64,
    /// Planned one-side incumbent tranche notional (`USD`) at trigger time (`M24B`).
    pub(crate) planned_tranche_notional_usd: f64,
    /// Planned L2 basis sacrifice (`(eff_voluntary_exit_bp - eff_l2).max(0.0)` in `bps`, `M24B`).
    pub(crate) planned_sacrifice_bps: f64,
    /// Conservative challenger exit-hurdle floor (`<= 0.0`, `M25A`).
    pub(crate) expected_exit_bp_floor: f64,
    /// True when the unlocked challenger clip is strictly smaller than `requested_notional_usd`.
    pub(crate) downsized_challenger: bool,
}

impl RotationDecision {
    #[must_use]
    pub(crate) fn to_exit_override(self) -> RotationExitOverride {
        RotationExitOverride {
            target_exit_bp: self.target_exit_bp,
            force_ioc: self.force_ioc,
            max_close_qty: self.max_close_qty,
        }
    }
}

/// Selected single- or bounded two-incumbent rotation plan targeting one challenger
/// (`Milestone 22A + Milestone 26A`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RotationPlan {
    pub(crate) legs: Vec<RotationDecision>,
    pub(crate) release_hurdle: Option<PairReleaseHurdle>,
    pub(crate) joint_net_rotation_gain_bps: f64,
    /// True once the first leg of a two-incumbent plan has dispatched/filled in the current tick.
    pub(crate) first_leg_fired: bool,
    /// Available only for an exact, priced release executed by this plan.
    pub(crate) first_sacrifice_bps: Option<f64>,
}

impl RotationPlan {
    #[must_use]
    pub(crate) fn single(dec: RotationDecision) -> Self {
        Self {
            joint_net_rotation_gain_bps: dec.net_rotation_gain_bps,
            legs: vec![dec],
            release_hurdle: None,
            first_leg_fired: false,
            first_sacrifice_bps: None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn into_single(mut self) -> Option<RotationDecision> {
        (self.legs.len() == 1).then(|| self.legs.remove(0))
    }

    #[must_use]
    pub(crate) fn leg_for_slot(&self, slot_idx: usize) -> Option<RotationDecision> {
        self.legs
            .iter()
            .find(|d| d.incumbent_slot_idx == slot_idx)
            .copied()
    }

    pub(crate) fn set_leg_target_exit_bp(&mut self, slot_idx: usize, target_exit_bp: f64) {
        if let Some(leg) = self
            .legs
            .iter_mut()
            .find(|d| d.incumbent_slot_idx == slot_idx)
        {
            leg.target_exit_bp = target_exit_bp;
        }
    }

    #[must_use]
    pub(crate) fn contains_incumbent(&self, slot_idx: usize) -> bool {
        self.legs.iter().any(|d| d.incumbent_slot_idx == slot_idx)
    }

    #[must_use]
    pub(crate) fn is_pair(&self) -> bool {
        self.legs.len() > 1
    }

    /// Continue a split only with its original tranche weights. A pending release
    /// keeps its worst-case cost. Attribution estimates must never buy more slack.
    #[must_use]
    pub(crate) fn after_dispatch(
        mut self,
        slot: usize,
        before: Decimal,
        dispatch: Option<(Decimal, Option<f64>)>,
    ) -> Option<Self> {
        if !self.is_pair() || self.first_leg_fired || before <= Decimal::ZERO {
            return None;
        }
        let first = self.remove_incumbent(slot)?;
        let second = self.legs.first()?;
        if self
            .release_hurdle?
            .first_slot_for_second(second.incumbent_slot_idx)?
            != slot
            || first.challenger_slot_idx != second.challenger_slot_idx
        {
            return None;
        }
        let planned = first.max_close_qty.unwrap_or(before);
        if planned <= Decimal::ZERO || planned > before {
            return None;
        }
        let (qty, realized_edge) = dispatch?;
        if qty != planned {
            return None;
        }
        self.first_sacrifice_bps = match realized_edge {
            Some(edge) if edge.is_finite() => {
                let cost = first.eff_voluntary_exit_bp - edge;
                if !cost.is_finite() {
                    return None;
                }
                Some(cost.max(0.0))
            }
            _ => None,
        };
        self.first_leg_fired = true;
        Some(self)
    }

    pub(crate) fn remove_incumbent(&mut self, slot_idx: usize) -> Option<RotationDecision> {
        let pos = self
            .legs
            .iter()
            .position(|d| d.incumbent_slot_idx == slot_idx)?;
        Some(self.legs.remove(pos))
    }
}

/// Compute L1 touch close edge (`bps`) for closing a balanced paired position (`pos_sign`:
/// `+1` = Long Primary / Short Hedge, `-1` = Short Primary / Long Hedge).
#[must_use]
pub(crate) fn evaluate_incumbent_l1_close_edge(
    eval_primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    pos_sign: i8,
) -> Option<f64> {
    if pos_sign == 0 {
        return None;
    }
    let (pb, pa, hb, ha) = (
        eval_primary.bid_px.to_f64()?,
        eval_primary.ask_px.to_f64()?,
        hedge.bid_px.to_f64()?,
        hedge.ask_px.to_f64()?,
    );
    if !(pb.is_finite()
        && pa.is_finite()
        && hb.is_finite()
        && ha.is_finite()
        && pb > 0.0
        && pa > pb
        && hb > 0.0
        && ha > hb)
    {
        return None;
    }
    let close_l1_edge_bp = if pos_sign < 0 {
        (hb / pa - 1.0) * 1e4
    } else {
        (pb / ha - 1.0) * 1e4
    };
    close_l1_edge_bp.is_finite().then_some(close_l1_edge_bp)
}

/// Compute executable `(close_l1_edge_bp, close_l2_vwap_edge_bp)` for closing a balanced paired
/// position (`pos_sign`: `+1` = Long Primary / Short Hedge, `-1` = Short Primary / Long Hedge)
/// across `close_qty` on FX-normalized books `(eval_primary, hedge)`.
#[must_use]
pub(crate) fn evaluate_incumbent_close_edges(
    eval_primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    pos_sign: i8,
    close_qty: Decimal,
    slippage_bps: f64,
) -> Option<(f64, f64)> {
    if close_qty <= Decimal::ZERO || !slippage_bps.is_finite() {
        return None;
    }
    let close_l1_edge_bp = evaluate_incumbent_l1_close_edge(eval_primary, hedge, pos_sign)?;
    let dir_primary_buy = pos_sign < 0;
    let p_lim = crate::strategy::pair_basis::protective_unwind_price(
        eval_primary,
        dir_primary_buy,
        slippage_bps,
    )
    .ok()?;
    let h_lim =
        crate::strategy::pair_basis::protective_unwind_price(hedge, !dir_primary_buy, slippage_bps)
            .ok()?;
    let close_l2_vwap_edge_bp = pair_crossing_vwap_edge_bps(
        eval_primary,
        hedge,
        dir_primary_buy,
        p_lim,
        h_lim,
        close_qty,
    )?;
    if !close_l2_vwap_edge_bp.is_finite() {
        return None;
    }
    Some((close_l1_edge_bp, close_l2_vwap_edge_bp))
}

/// Select at most ONE `(incumbent, challenger)` opportunity-cost rotation maximizing size-adjusted
/// `net_rotation_gain_bps` (full-unwind wrapper preserving M22 unit-test signature).
#[cfg(test)]
pub(crate) fn select_cap_rotation<F>(
    cfg: &CapRotationConfig,
    now_ms: u64,
    last_rotation_ms: Option<u64>,
    incumbents: &[RotationIncumbentCandidate],
    challengers: &[RotationChallengerCandidate],
    mut post_close_unlocked_cap: F,
) -> Option<RotationDecision>
where
    F: FnMut(usize, usize) -> Option<f64>,
{
    select_cap_rotation_with_tranches(
        cfg,
        now_ms,
        last_rotation_ms,
        incumbents,
        challengers,
        |inc_idx, chal_idx, _| {
            let u = post_close_unlocked_cap(inc_idx, chal_idx)?;
            let net_edge_bp = challengers
                .iter()
                .find(|c| c.slot_idx == chal_idx)?
                .net_edge_bp;
            Some(UnlockedChallengerAllocation {
                executable_notional_usd: u,
                net_edge_bp,
            })
        },
        |_, _| None,
    )
}

/// Select at most ONE `(incumbent, challenger)` opportunity-cost rotation maximizing size-adjusted
/// `net_rotation_gain_bps`, supporting optional stub-safe partial-tranche unwinding (`Pillar 23A`)
/// and L2-feasible downsized-challenger co-sizing (`Pillar 24A`).
///
/// - `post_close_unlocked_cap(inc_slot_idx, chal_slot_idx, release_frac)` returns
///   `Some(UnlockedChallengerAllocation)` when releasing `release_frac` (`in (0, 1]`) of `inc`'s
///   portfolio notional + per-venue open/margin + allocator margin makes `chal` admissible.
/// - `eval_partial_close_edges(inc_slot_idx, tranche_qty)` returns executable
///   `(close_l1_edge_bp, close_l2_vwap_edge_bp)` for unwinding `tranche_qty` on `inc`.
pub(crate) fn select_cap_rotation_with_tranches<F, E>(
    cfg: &CapRotationConfig,
    now_ms: u64,
    last_rotation_ms: Option<u64>,
    incumbents: &[RotationIncumbentCandidate],
    challengers: &[RotationChallengerCandidate],
    mut post_close_unlocked_cap: F,
    mut eval_partial_close_edges: E,
) -> Option<RotationDecision>
where
    F: FnMut(usize, usize, f64) -> Option<UnlockedChallengerAllocation>,
    E: FnMut(usize, Decimal) -> Option<(f64, f64)>,
{
    if !cfg.enabled
        || incumbents.is_empty()
        || challengers.is_empty()
        || !cfg.min_net_rotation_gain_bps.is_finite()
        || cfg.min_net_rotation_gain_bps <= 0.0
        || !cfg.exit_edge_floor_bps.is_finite()
    {
        return None;
    }
    if let Some(prev_ms) = last_rotation_ms
        && now_ms < prev_ms.saturating_add(cfg.cooldown_ms)
    {
        return None;
    }

    let mut best: Option<((f64, f64, usize, usize), RotationDecision)> = None;
    for inc in incumbents {
        if inc.hold_ms < cfg.min_hold_dwell_ms
            || !inc.open_notional_usd.is_finite()
            || inc.open_notional_usd <= 0.0
            || !inc.eff_voluntary_exit_bp.is_finite()
            || !inc.close_l1_edge_bp.is_finite()
            || inc.close_l2_vwap_edge_bp.is_some_and(|l2| !l2.is_finite())
            || !inc.incumbent_carry_bps.is_finite()
        {
            continue;
        }
        // Hard L1 spread-blowout protection; L2 floor checked per full/partial tranche below.
        if inc.close_l1_edge_bp < cfg.exit_edge_floor_bps {
            continue;
        }
        if !cfg.allow_partial_tranche
            && inc
                .close_l2_vwap_edge_bp
                .is_none_or(|l2| l2 < cfg.exit_edge_floor_bps)
        {
            continue;
        }
        // Never rotate an incumbent that is already exiting naturally at both L1 and L2.
        if inc.close_l1_edge_bp >= inc.eff_voluntary_exit_bp
            && inc
                .close_l2_vwap_edge_bp
                .is_some_and(|l2| l2 >= inc.eff_voluntary_exit_bp)
        {
            continue;
        }
        if cfg
            .max_incumbent_carry_bps
            .is_some_and(|cap| inc.incumbent_carry_bps > cap)
        {
            continue;
        }

        for chal in challengers {
            if chal.slot_idx == inc.slot_idx
                || !chal.net_edge_bp.is_finite()
                || chal.net_edge_bp <= 0.0
                || !chal.expected_exit_bp_floor.is_finite()
                || !chal.requested_notional_usd.is_finite()
                || chal.requested_notional_usd <= 0.0
                || !chal.min_executable_notional_usd.is_finite()
                || chal.min_executable_notional_usd <= 0.0
            {
                continue;
            }
            let Some(full_alloc) = post_close_unlocked_cap(inc.slot_idx, chal.slot_idx, 1.0) else {
                continue;
            };
            if !full_alloc.executable_notional_usd.is_finite()
                || full_alloc.executable_notional_usd + 1e-6 < chal.min_executable_notional_usd
            {
                continue;
            }
            let full_chal_ntl_usd = chal
                .requested_notional_usd
                .min(full_alloc.executable_notional_usd);
            if full_chal_ntl_usd <= 0.0 {
                continue;
            }
            let Some(chosen) = cosize::solve_pair_tranche(
                cfg,
                inc,
                chal,
                full_alloc,
                full_chal_ntl_usd,
                &mut post_close_unlocked_cap,
                &mut eval_partial_close_edges,
            ) else {
                continue;
            };
            let dec = chosen.decision;
            let key = (
                dec.net_rotation_gain_bps,
                chosen.chal_rt_edge_bp,
                inc.slot_idx,
                chal.slot_idx,
            );
            let better = best.as_ref().is_none_or(|(cur_key, _)| {
                key.0
                    .total_cmp(&cur_key.0)
                    .then_with(|| key.1.total_cmp(&cur_key.1))
                    .then_with(|| cur_key.2.cmp(&key.2))
                    .then_with(|| cur_key.3.cmp(&key.3))
                    .is_gt()
            });
            if better {
                best = Some((key, dec));
            }
        }
    }
    best.map(|(_, d)| d)
}

/// Select a single-incumbent rotation plan, falling back to a bounded two-incumbent split-release
/// plan ONLY when `cfg.max_incumbents_per_rotation >= 2` and no single incumbent qualifies
/// (`Milestone 26A`).
///
/// - `inc_pair_eligible` is aligned with `incumbents` and marks which balanced incumbents are
///   allowed inside a two-incumbent split-release (`false` for resting passive exits).
/// - `post_close_unlocked_releases(releases, chal_slot_idx)` evaluates post-release challenger
///   headroom when releasing `releases: &[(inc_slot_idx, release_frac)]` simultaneously.
#[allow(clippy::too_many_arguments)]
pub(crate) fn select_cap_rotation_plan<F, E>(
    cfg: &CapRotationConfig,
    now_ms: u64,
    last_rotation_ms: Option<u64>,
    incumbents: &[RotationIncumbentCandidate],
    inc_pair_eligible: &[bool],
    challengers: &[RotationChallengerCandidate],
    mut post_close_unlocked_releases: F,
    mut eval_partial_close_edges: E,
) -> Option<RotationPlan>
where
    F: FnMut(&[(usize, f64)], usize) -> Option<UnlockedChallengerAllocation>,
    E: FnMut(usize, Decimal) -> Option<(f64, f64)>,
{
    if let Some(single) = select_cap_rotation_with_tranches(
        cfg,
        now_ms,
        last_rotation_ms,
        incumbents,
        challengers,
        |inc_idx, chal_idx, frac| post_close_unlocked_releases(&[(inc_idx, frac)], chal_idx),
        &mut eval_partial_close_edges,
    ) {
        return Some(RotationPlan::single(single));
    }
    if cfg.max_incumbents_per_rotation < 2 {
        return None;
    }
    pair::select_two_incumbent_rotation(
        cfg,
        now_ms,
        last_rotation_ms,
        incumbents,
        inc_pair_eligible,
        challengers,
        &mut post_close_unlocked_releases,
        &mut eval_partial_close_edges,
    )
}

#[cfg(test)]
#[path = "basis_rotation_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "basis_rotation_m26_tests.rs"]
mod m26_tests;
