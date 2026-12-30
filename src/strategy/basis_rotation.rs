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

fn is_false(v: &bool) -> bool {
    !*v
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
    /// Current L2 crossing-VWAP close edge across the full closable clip (`bps`).
    pub(crate) close_l2_vwap_edge_bp: f64,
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
    if pos_sign == 0 || close_qty <= Decimal::ZERO || !slippage_bps.is_finite() {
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
    let dir_primary_buy = pos_sign < 0;
    let close_l1_edge_bp = if dir_primary_buy {
        (hb / pa - 1.0) * 1e4
    } else {
        (pb / ha - 1.0) * 1e4
    };
    if !close_l1_edge_bp.is_finite() {
        return None;
    }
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
        |inc_idx, chal_idx, _| post_close_unlocked_cap(inc_idx, chal_idx),
        |_, _| None,
    )
}

/// Select at most ONE `(incumbent, challenger)` opportunity-cost rotation maximizing size-adjusted
/// `net_rotation_gain_bps`, supporting optional stub-safe partial-tranche unwinding (`Pillar 23A`).
///
/// - `post_close_unlocked_cap(inc_slot_idx, chal_slot_idx, release_frac)` returns
///   `Some(unlocked_one_side_usd)` when releasing `release_frac` (`in (0, 1]`) of `inc`'s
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
    F: FnMut(usize, usize, f64) -> Option<f64>,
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
            || !inc.close_l2_vwap_edge_bp.is_finite()
            || !inc.incumbent_carry_bps.is_finite()
        {
            continue;
        }
        // Hard L1 spread-blowout protection; L2 floor checked per full/partial tranche below.
        if inc.close_l1_edge_bp < cfg.exit_edge_floor_bps {
            continue;
        }
        if !cfg.allow_partial_tranche && inc.close_l2_vwap_edge_bp < cfg.exit_edge_floor_bps {
            continue;
        }
        // Never rotate an incumbent that is already exiting naturally at both L1 and L2.
        if inc.close_l1_edge_bp >= inc.eff_voluntary_exit_bp
            && inc.close_l2_vwap_edge_bp >= inc.eff_voluntary_exit_bp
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
            let Some(full_unlocked_usd) = post_close_unlocked_cap(inc.slot_idx, chal.slot_idx, 1.0)
            else {
                continue;
            };
            if !full_unlocked_usd.is_finite()
                || full_unlocked_usd + 1e-6 < chal.min_executable_notional_usd
            {
                continue;
            }
            let chal_ntl_usd = chal.requested_notional_usd.min(full_unlocked_usd);
            if chal_ntl_usd <= 0.0 {
                continue;
            }
            let chal_rt_edge_bp = chal.net_edge_bp + chal.expected_exit_bp_floor.min(0.0);
            if !chal_rt_edge_bp.is_finite() || chal_rt_edge_bp <= 0.0 {
                continue;
            }

            let mut tranche_usd = inc.open_notional_usd;
            let mut max_close_qty: Option<Decimal> = None;
            let mut eff_l1 = inc.close_l1_edge_bp;
            let mut eff_l2 = inc.close_l2_vwap_edge_bp;

            if cfg.allow_partial_tranche
                && let Some(ps) = inc.partial
                && ps.close_qty > ps.min_partial_qty
                && ps.shared_step > Decimal::ZERO
            {
                let total_units = (ps.close_qty / ps.shared_step)
                    .round_dp_with_strategy(0, RoundingStrategy::ToNegativeInfinity)
                    .to_u64()
                    .unwrap_or(0);
                let min_partial_units = (ps.min_partial_qty / ps.shared_step)
                    .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
                    .to_u64()
                    .unwrap_or(u64::MAX)
                    .max(1);
                let min_rem_units = (ps.min_remaining_qty / ps.shared_step)
                    .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
                    .to_u64()
                    .unwrap_or(u64::MAX);
                let min_dust_units = (ps.dust_qty / ps.shared_step)
                    .round_dp_with_strategy(0, RoundingStrategy::ToNegativeInfinity)
                    .to_u64()
                    .unwrap_or(u64::MAX)
                    .saturating_add(1);
                let keep_min_units = min_rem_units.max(min_dust_units);
                if total_units > keep_min_units {
                    let max_partial_units = total_units - keep_min_units;
                    if min_partial_units <= max_partial_units {
                        let mut lo = min_partial_units;
                        let mut hi = max_partial_units;
                        let mut found: Option<(Decimal, f64)> = None;
                        while lo <= hi {
                            let mid = lo + (hi - lo) / 2;
                            let qty = (Decimal::from(mid) * ps.shared_step).normalize();
                            let rem = (ps.close_qty - qty).max(Decimal::ZERO);
                            if qty < ps.close_qty
                                && qty >= ps.min_partial_qty
                                && rem > ps.dust_qty
                                && rem >= ps.min_remaining_qty
                                && let Some(frac) = (qty / ps.close_qty).to_f64()
                                && frac.is_finite()
                                && frac > 0.0
                                && frac < 1.0
                                && post_close_unlocked_cap(inc.slot_idx, chal.slot_idx, frac)
                                    .is_some_and(|u| u.is_finite() && u + 1e-6 >= chal_ntl_usd)
                            {
                                found = Some((qty, frac));
                                if mid == min_partial_units {
                                    break;
                                }
                                hi = mid - 1;
                            } else {
                                lo = mid + 1;
                            }
                        }
                        if let Some((snapped, actual_frac)) = found
                            && let Some((p_l1, p_l2)) =
                                eval_partial_close_edges(inc.slot_idx, snapped)
                            && p_l1.is_finite()
                            && p_l2.is_finite()
                        {
                            tranche_usd = inc.open_notional_usd * actual_frac;
                            max_close_qty = Some(snapped);
                            eff_l1 = p_l1;
                            eff_l2 = p_l2;
                        }
                    }
                }
            }

            if eff_l1 < cfg.exit_edge_floor_bps || eff_l2 < cfg.exit_edge_floor_bps {
                continue;
            }
            if eff_l1 >= inc.eff_voluntary_exit_bp && eff_l2 >= inc.eff_voluntary_exit_bp {
                continue;
            }
            let inc_sacrifice_bps =
                (inc.eff_voluntary_exit_bp - eff_l2).max(0.0) + inc.incumbent_carry_bps;
            if !inc_sacrifice_bps.is_finite() {
                continue;
            }

            // Capital-weighted scaling capped at 1.0 over the unwound tranche prevents destroying
            // a large tranche to fund a tiny challenger whose USD gain cannot cover exit cost.
            let scale_ratio = (chal_ntl_usd / tranche_usd).min(1.0);
            let chal_effective_bps = chal_rt_edge_bp * scale_ratio;
            let net_gain_bps = chal_effective_bps - inc_sacrifice_bps;
            if !net_gain_bps.is_finite() || net_gain_bps < cfg.min_net_rotation_gain_bps {
                continue;
            }
            let headroom_bp =
                chal_effective_bps - inc.incumbent_carry_bps - cfg.min_net_rotation_gain_bps;
            let target_exit_bp =
                (inc.eff_voluntary_exit_bp - headroom_bp).max(cfg.exit_edge_floor_bps);
            if !target_exit_bp.is_finite() || eff_l1 < target_exit_bp || eff_l2 < target_exit_bp {
                continue;
            }
            let dec = RotationDecision {
                incumbent_slot_idx: inc.slot_idx,
                challenger_slot_idx: chal.slot_idx,
                target_exit_bp,
                net_rotation_gain_bps: net_gain_bps,
                force_ioc: cfg.force_ioc,
                max_close_qty,
            };
            let key = (net_gain_bps, chal_rt_edge_bp, inc.slot_idx, chal.slot_idx);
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

#[cfg(test)]
#[path = "basis_rotation_tests.rs"]
mod tests;
