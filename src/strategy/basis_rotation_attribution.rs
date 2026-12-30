//! Structured per-pair cap-rotation attribution summaries shared across live, shadow,
//! and dual-kernel replay reports (`Milestone 24B`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Per-`(incumbent, challenger)` pair breakdown of saturated-cap rotation activity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RotationPairAttribution {
    pub incumbent_symbol: String,
    pub challenger_symbol: String,
    /// Completed/filled rotation exits (full + partial, IOC + preempt-settled).
    pub rotations: u64,
    /// Subset of `rotations` that used a partial-tranche cap (`max_close_qty.is_some()`).
    pub partial_tranches: u64,
    /// Subset of `rotations` co-sized for a downsized challenger clip (`Pillar 24A`).
    pub downsized_challengers: u64,
    /// Resting passive exits preempted by cap rotation for this pair (`Pillar 23B`).
    pub passive_preempts: u64,
    /// Cumulative one-side incumbent notional actually rotated out (`USD`).
    pub total_rotated_notional_usd: f64,
    /// Notional-weighted mean basis sacrifice (`(eff_voluntary_exit_bp - close_bp).max(0)` in `bps`).
    pub realized_sacrifice_bps: f64,
    /// Notional-weighted mean expected `net_rotation_gain_bps` at trigger time (`bps`).
    pub expected_net_gain_bps: f64,
}

/// Compact portfolio-wide cap-rotation attribution summary emitted when any rotation or
/// passive-exit preemption occurs (`None` / omitted from JSON otherwise).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RotationAttributionSummary {
    pub total_rotations: u64,
    pub total_partial_tranches: u64,
    pub total_downsized_challengers: u64,
    pub total_passive_preempts: u64,
    pub total_rotated_notional_usd: f64,
    /// Portfolio notional-weighted mean basis sacrifice (`bps`).
    pub realized_sacrifice_bps: f64,
    /// Portfolio notional-weighted mean expected net rotation gain (`bps`).
    pub expected_net_gain_bps: f64,
    pub pairs: Vec<RotationPairAttribution>,
}

/// Single realized/emitted rotation event passed into [`RotationAttributionAccumulator`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct RotationEvent {
    pub(crate) incumbent_slot_idx: usize,
    pub(crate) challenger_slot_idx: usize,
    pub(crate) is_partial: bool,
    pub(crate) downsized_challenger: bool,
    pub(crate) rotated_notional_usd: f64,
    pub(crate) realized_sacrifice_bps: f64,
    pub(crate) expected_net_gain_bps: f64,
}

#[derive(Debug, Clone, Copy, Default)]
struct PairAgg {
    rotations: u64,
    partial_tranches: u64,
    downsized_challengers: u64,
    passive_preempts: u64,
    total_rotated_notional_usd: f64,
    weighted_sacrifice_sum: f64,
    weighted_gain_sum: f64,
}

/// Incremental zero-I/O accumulator tracking per-pair rotation & preemption attribution.
#[derive(Debug, Clone, Default)]
pub(crate) struct RotationAttributionAccumulator {
    by_pair: BTreeMap<(usize, usize), PairAgg>,
}

impl RotationAttributionAccumulator {
    pub(crate) fn record_passive_preempt(
        &mut self,
        incumbent_slot_idx: usize,
        challenger_slot_idx: usize,
    ) {
        self.by_pair
            .entry((incumbent_slot_idx, challenger_slot_idx))
            .or_default()
            .passive_preempts += 1;
    }

    pub(crate) fn record_rotation(&mut self, ev: RotationEvent) {
        if !ev.rotated_notional_usd.is_finite() || ev.rotated_notional_usd <= 0.0 {
            return;
        }
        let sac = if ev.realized_sacrifice_bps.is_finite() {
            ev.realized_sacrifice_bps.max(0.0)
        } else {
            0.0
        };
        let gain = if ev.expected_net_gain_bps.is_finite() {
            ev.expected_net_gain_bps
        } else {
            0.0
        };
        let entry = self
            .by_pair
            .entry((ev.incumbent_slot_idx, ev.challenger_slot_idx))
            .or_default();
        entry.rotations += 1;
        if ev.is_partial {
            entry.partial_tranches += 1;
        }
        if ev.downsized_challenger {
            entry.downsized_challengers += 1;
        }
        entry.total_rotated_notional_usd += ev.rotated_notional_usd;
        entry.weighted_sacrifice_sum += ev.rotated_notional_usd * sac;
        entry.weighted_gain_sum += ev.rotated_notional_usd * gain;
    }

    /// Finalize into a deterministic summary sorted by `(incumbent_symbol, challenger_symbol)`,
    /// returning `None` when zero rotations and zero passive preempts occurred.
    #[must_use]
    pub(crate) fn finalize(&self, slot_names: &[&str]) -> Option<RotationAttributionSummary> {
        if self.by_pair.is_empty() {
            return None;
        }
        let mut total_rotations = 0_u64;
        let mut total_partial_tranches = 0_u64;
        let mut total_downsized_challengers = 0_u64;
        let mut total_passive_preempts = 0_u64;
        let mut total_rotated_notional_usd = 0.0_f64;
        let mut total_weighted_sacrifice = 0.0_f64;
        let mut total_weighted_gain = 0.0_f64;
        let mut pairs = Vec::with_capacity(self.by_pair.len());

        for (&(inc_idx, chal_idx), agg) in &self.by_pair {
            if agg.rotations == 0 && agg.passive_preempts == 0 {
                continue;
            }
            let inc_sym = slot_names
                .get(inc_idx)
                .copied()
                .unwrap_or("unknown")
                .to_owned();
            let chal_sym = slot_names
                .get(chal_idx)
                .copied()
                .unwrap_or("unknown")
                .to_owned();
            let realized_sacrifice_bps = if agg.total_rotated_notional_usd > 0.0 {
                agg.weighted_sacrifice_sum / agg.total_rotated_notional_usd
            } else {
                0.0
            };
            let expected_net_gain_bps = if agg.total_rotated_notional_usd > 0.0 {
                agg.weighted_gain_sum / agg.total_rotated_notional_usd
            } else {
                0.0
            };
            total_rotations += agg.rotations;
            total_partial_tranches += agg.partial_tranches;
            total_downsized_challengers += agg.downsized_challengers;
            total_passive_preempts += agg.passive_preempts;
            total_rotated_notional_usd += agg.total_rotated_notional_usd;
            total_weighted_sacrifice += agg.weighted_sacrifice_sum;
            total_weighted_gain += agg.weighted_gain_sum;
            pairs.push(RotationPairAttribution {
                incumbent_symbol: inc_sym,
                challenger_symbol: chal_sym,
                rotations: agg.rotations,
                partial_tranches: agg.partial_tranches,
                downsized_challengers: agg.downsized_challengers,
                passive_preempts: agg.passive_preempts,
                total_rotated_notional_usd: agg.total_rotated_notional_usd,
                realized_sacrifice_bps,
                expected_net_gain_bps,
            });
        }
        if pairs.is_empty() {
            return None;
        }
        pairs.sort_by(|a, b| {
            a.incumbent_symbol
                .cmp(&b.incumbent_symbol)
                .then_with(|| a.challenger_symbol.cmp(&b.challenger_symbol))
        });
        let realized_sacrifice_bps = if total_rotated_notional_usd > 0.0 {
            total_weighted_sacrifice / total_rotated_notional_usd
        } else {
            0.0
        };
        let expected_net_gain_bps = if total_rotated_notional_usd > 0.0 {
            total_weighted_gain / total_rotated_notional_usd
        } else {
            0.0
        };
        Some(RotationAttributionSummary {
            total_rotations,
            total_partial_tranches,
            total_downsized_challengers,
            total_passive_preempts,
            total_rotated_notional_usd,
            realized_sacrifice_bps,
            expected_net_gain_bps,
            pairs,
        })
    }
}
