//! Structured per-pair cap-rotation attribution summaries shared across live, shadow,
//! and dual-kernel replay reports (`Milestone 24B + Milestone 25A`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Per-`(incumbent, challenger)` pair breakdown of saturated-cap rotation activity,
/// including closed-loop challenger conversion and realized net rotation gain (`Milestone 25A`).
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
    /// Number of completed rotation episodes whose promoted challenger executed a paired entry
    /// fill during its active priority window (`Milestone 25A`).
    #[serde(default)]
    pub challengers_filled: u64,
    /// Number of completed rotation episodes whose priority window closed/expired without a
    /// paired challenger conversion (`Milestone 25A`). Always satisfies
    /// `challengers_filled + priority_windows_expired == rotations` in finalized reports.
    #[serde(default)]
    pub priority_windows_expired: u64,
    /// Cumulative one-side USD notional actually captured by converted challengers (`Milestone 25A`).
    #[serde(default)]
    pub captured_challenger_notional_usd: f64,
    /// Captured-notional-weighted mean execution-realized challenger net entry edge
    /// (`realized_gross_entry_spread_bps - rt_fee_bps` in `bps`, `0.0` if no priced fill).
    #[serde(default)]
    pub realized_challenger_entry_edge_bps: f64,
    /// Rotated-notional-weighted mean execution-realized net rotation gain across all priced
    /// settled rotation episodes (`bps`): converted episodes contribute
    /// `(realized_net_entry_edge_bps + expected_exit_bp_floor) * (captured / rotated).min(1) - realized_sacrifice_bps`,
    /// while expired/unconverted episodes contribute `-realized_sacrifice_bps`.
    #[serde(default)]
    pub realized_net_rotation_gain_bps: f64,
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
    /// Portfolio total converted challenger entries (`Milestone 25A`).
    #[serde(default)]
    pub total_challengers_filled: u64,
    /// Portfolio total expired/unconverted priority windows (`Milestone 25A`).
    #[serde(default)]
    pub total_priority_windows_expired: u64,
    /// Portfolio cumulative one-side USD notional captured by converted challengers (`Milestone 25A`).
    #[serde(default)]
    pub total_captured_challenger_notional_usd: f64,
    /// Portfolio captured-notional-weighted mean realized challenger net entry edge (`bps`).
    #[serde(default)]
    pub realized_challenger_entry_edge_bps: f64,
    /// Portfolio rotated-notional-weighted mean execution-realized net rotation gain (`bps`).
    #[serde(default)]
    pub realized_net_rotation_gain_bps: f64,
    pub pairs: Vec<RotationPairAttribution>,
}

impl RotationAttributionSummary {
    /// Verify closed-loop conservation and finiteness invariants across the portfolio and every pair.
    #[must_use]
    pub fn conservation_invariants_hold(&self) -> bool {
        if self
            .total_challengers_filled
            .saturating_add(self.total_priority_windows_expired)
            != self.total_rotations
        {
            return false;
        }
        let scalars_ok = self.total_rotated_notional_usd.is_finite()
            && self.total_rotated_notional_usd >= 0.0
            && self.total_captured_challenger_notional_usd.is_finite()
            && self.total_captured_challenger_notional_usd >= 0.0
            && self.realized_sacrifice_bps.is_finite()
            && self.expected_net_gain_bps.is_finite()
            && self.realized_challenger_entry_edge_bps.is_finite()
            && self.realized_net_rotation_gain_bps.is_finite();
        if !scalars_ok {
            return false;
        }
        let mut sum_rot = 0_u64;
        let mut sum_filled = 0_u64;
        let mut sum_exp = 0_u64;
        for p in &self.pairs {
            if p.challengers_filled
                .saturating_add(p.priority_windows_expired)
                != p.rotations
            {
                return false;
            }
            if !p.total_rotated_notional_usd.is_finite()
                || p.total_rotated_notional_usd < 0.0
                || !p.captured_challenger_notional_usd.is_finite()
                || p.captured_challenger_notional_usd < 0.0
                || !p.realized_sacrifice_bps.is_finite()
                || !p.expected_net_gain_bps.is_finite()
                || !p.realized_challenger_entry_edge_bps.is_finite()
                || !p.realized_net_rotation_gain_bps.is_finite()
            {
                return false;
            }
            sum_rot = sum_rot.saturating_add(p.rotations);
            sum_filled = sum_filled.saturating_add(p.challengers_filled);
            sum_exp = sum_exp.saturating_add(p.priority_windows_expired);
        }
        sum_rot == self.total_rotations
            && sum_filled == self.total_challengers_filled
            && sum_exp == self.total_priority_windows_expired
    }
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

/// Open closed-loop rotation episode awaiting either challenger conversion or priority expiration.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingChallengerCapture {
    pub(crate) incumbent_slot_idx: usize,
    pub(crate) challenger_slot_idx: usize,
    pub(crate) rotated_notional_usd: f64,
    pub(crate) realized_sacrifice_bps: f64,
    pub(crate) expected_exit_bp_floor: f64,
    pub(crate) armed_ms: u64,
    pub(crate) until_ms: u64,
}

impl PendingChallengerCapture {
    /// True while `now_ms` remains inside the priority window (`[armed_ms, until_ms)` when
    /// `cooldown_ms > 0`, or the single instant `now_ms == armed_ms` when `cooldown_ms == 0`).
    #[must_use]
    pub(crate) fn is_within_window(&self, now_ms: u64) -> bool {
        now_ms < self.until_ms || (self.until_ms == self.armed_ms && now_ms == self.armed_ms)
    }
}

/// Realized paired entry fill observed on a promoted challenger during its priority window.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChallengerCaptureFill {
    pub(crate) captured_notional_usd: f64,
    /// Execution-realized net entry edge (`realized_gross_entry_spread_bps - rt_fee_bps`), or
    /// `None` when fill price / FX was unavailable (still counts fill & notional without
    /// fabricating `0.0 bps` into bps averages).
    pub(crate) realized_net_entry_edge_bps: Option<f64>,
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
    challengers_filled: u64,
    priority_windows_expired: u64,
    captured_challenger_notional_usd: f64,
    priced_captured_notional_usd: f64,
    weighted_chal_entry_edge_sum: f64,
    priced_realized_gain_notional_usd: f64,
    weighted_realized_gain_sum: f64,
}

/// Incremental zero-I/O accumulator tracking per-pair rotation, preemption, and closed-loop
/// challenger conversion attribution.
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

    /// Record a closed-loop challenger conversion against an open [`PendingChallengerCapture`].
    pub(crate) fn record_challenger_capture(
        &mut self,
        cap: PendingChallengerCapture,
        fill: ChallengerCaptureFill,
    ) {
        if !cap.rotated_notional_usd.is_finite() || cap.rotated_notional_usd <= 0.0 {
            return;
        }
        if !fill.captured_notional_usd.is_finite() || fill.captured_notional_usd <= 0.0 {
            self.record_priority_window_expired(cap);
            return;
        }
        let sac = if cap.realized_sacrifice_bps.is_finite() {
            cap.realized_sacrifice_bps.max(0.0)
        } else {
            0.0
        };
        let exit_floor = if cap.expected_exit_bp_floor.is_finite() {
            cap.expected_exit_bp_floor.min(0.0)
        } else {
            0.0
        };
        let entry = self
            .by_pair
            .entry((cap.incumbent_slot_idx, cap.challenger_slot_idx))
            .or_default();
        entry.challengers_filled += 1;
        entry.captured_challenger_notional_usd += fill.captured_notional_usd;
        if let Some(net_edge) = fill.realized_net_entry_edge_bps.filter(|e| e.is_finite()) {
            entry.priced_captured_notional_usd += fill.captured_notional_usd;
            entry.weighted_chal_entry_edge_sum += fill.captured_notional_usd * net_edge;
            let scale_ratio = (fill.captured_notional_usd / cap.rotated_notional_usd).min(1.0);
            let realized_gain = (net_edge + exit_floor) * scale_ratio - sac;
            if realized_gain.is_finite() {
                entry.priced_realized_gain_notional_usd += cap.rotated_notional_usd;
                entry.weighted_realized_gain_sum += cap.rotated_notional_usd * realized_gain;
            }
        }
    }

    /// Record a closed-loop challenger conversion against one or more open
    /// [`PendingChallengerCapture`] legs (`Milestone 25A + 26A`). For multi-incumbent split
    /// releases, splits `fill.captured_notional_usd` pro-rata by `rotated_notional_usd` so total
    /// captured notional is conserved with zero double-counting and per-leg scale ratios match
    /// the joint conversion ratio.
    pub(crate) fn record_challenger_captures(
        &mut self,
        caps: &[PendingChallengerCapture],
        fill: ChallengerCaptureFill,
    ) {
        if caps.is_empty() {
            return;
        }
        if caps.len() == 1 {
            self.record_challenger_capture(caps[0], fill);
            return;
        }
        let sum_rot: f64 = caps
            .iter()
            .map(|c| c.rotated_notional_usd)
            .filter(|v| v.is_finite() && *v > 0.0)
            .sum();
        if !fill.captured_notional_usd.is_finite()
            || fill.captured_notional_usd <= 0.0
            || !sum_rot.is_finite()
            || sum_rot <= 0.0
        {
            for &cap in caps {
                self.record_priority_window_expired(cap);
            }
            return;
        }
        for &cap in caps {
            if !cap.rotated_notional_usd.is_finite() || cap.rotated_notional_usd <= 0.0 {
                continue;
            }
            let share_usd = fill.captured_notional_usd * (cap.rotated_notional_usd / sum_rot);
            self.record_challenger_capture(
                cap,
                ChallengerCaptureFill {
                    captured_notional_usd: share_usd,
                    realized_net_entry_edge_bps: fill.realized_net_entry_edge_bps,
                },
            );
        }
    }

    /// Record an expired / unconverted rotation priority window (realizing `-realized_sacrifice_bps`).
    pub(crate) fn record_priority_window_expired(&mut self, cap: PendingChallengerCapture) {
        if !cap.rotated_notional_usd.is_finite() || cap.rotated_notional_usd <= 0.0 {
            return;
        }
        let sac = if cap.realized_sacrifice_bps.is_finite() {
            cap.realized_sacrifice_bps.max(0.0)
        } else {
            0.0
        };
        let entry = self
            .by_pair
            .entry((cap.incumbent_slot_idx, cap.challenger_slot_idx))
            .or_default();
        entry.priority_windows_expired += 1;
        entry.priced_realized_gain_notional_usd += cap.rotated_notional_usd;
        entry.weighted_realized_gain_sum -= cap.rotated_notional_usd * sac;
    }

    /// Finalize into a deterministic summary sorted by `(incumbent_symbol, challenger_symbol)`,
    /// returning `None` when zero rotations and zero passive preempts occurred.
    #[cfg(any(test, feature = "legacy-routes"))]
    #[must_use]
    pub(crate) fn finalize(&self, slot_names: &[&str]) -> Option<RotationAttributionSummary> {
        self.finalize_with_unresolved(slot_names, &[])
    }

    /// Pure non-mutating finalizer that accounts for any still-open `unresolved` priority windows
    /// as expired in the returned snapshot so conservation invariants always hold.
    #[must_use]
    pub(crate) fn finalize_with_unresolved(
        &self,
        slot_names: &[&str],
        unresolved: &[PendingChallengerCapture],
    ) -> Option<RotationAttributionSummary> {
        if self.by_pair.is_empty() && unresolved.is_empty() {
            return None;
        }
        let mut by_pair = self.by_pair.clone();
        for &cap in unresolved {
            if !cap.rotated_notional_usd.is_finite() || cap.rotated_notional_usd <= 0.0 {
                continue;
            }
            let sac = if cap.realized_sacrifice_bps.is_finite() {
                cap.realized_sacrifice_bps.max(0.0)
            } else {
                0.0
            };
            let entry = by_pair
                .entry((cap.incumbent_slot_idx, cap.challenger_slot_idx))
                .or_default();
            entry.priority_windows_expired += 1;
            entry.priced_realized_gain_notional_usd += cap.rotated_notional_usd;
            entry.weighted_realized_gain_sum -= cap.rotated_notional_usd * sac;
        }
        let mut total_rotations = 0_u64;
        let mut total_partial_tranches = 0_u64;
        let mut total_downsized_challengers = 0_u64;
        let mut total_passive_preempts = 0_u64;
        let mut total_rotated_notional_usd = 0.0_f64;
        let mut total_weighted_sacrifice = 0.0_f64;
        let mut total_weighted_gain = 0.0_f64;
        let mut total_challengers_filled = 0_u64;
        let mut total_priority_windows_expired = 0_u64;
        let mut total_captured_challenger_notional_usd = 0.0_f64;
        let mut total_priced_captured_notional_usd = 0.0_f64;
        let mut total_weighted_chal_entry_edge = 0.0_f64;
        let mut total_priced_realized_gain_notional_usd = 0.0_f64;
        let mut total_weighted_realized_gain = 0.0_f64;
        let mut pairs = Vec::with_capacity(by_pair.len());

        for (&(inc_idx, chal_idx), agg) in &by_pair {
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
            let realized_challenger_entry_edge_bps = if agg.priced_captured_notional_usd > 0.0 {
                agg.weighted_chal_entry_edge_sum / agg.priced_captured_notional_usd
            } else {
                0.0
            };
            let realized_net_rotation_gain_bps = if agg.priced_realized_gain_notional_usd > 0.0 {
                agg.weighted_realized_gain_sum / agg.priced_realized_gain_notional_usd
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
            total_challengers_filled += agg.challengers_filled;
            total_priority_windows_expired += agg.priority_windows_expired;
            total_captured_challenger_notional_usd += agg.captured_challenger_notional_usd;
            total_priced_captured_notional_usd += agg.priced_captured_notional_usd;
            total_weighted_chal_entry_edge += agg.weighted_chal_entry_edge_sum;
            total_priced_realized_gain_notional_usd += agg.priced_realized_gain_notional_usd;
            total_weighted_realized_gain += agg.weighted_realized_gain_sum;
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
                challengers_filled: agg.challengers_filled,
                priority_windows_expired: agg.priority_windows_expired,
                captured_challenger_notional_usd: agg.captured_challenger_notional_usd,
                realized_challenger_entry_edge_bps,
                realized_net_rotation_gain_bps,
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
        let realized_challenger_entry_edge_bps = if total_priced_captured_notional_usd > 0.0 {
            total_weighted_chal_entry_edge / total_priced_captured_notional_usd
        } else {
            0.0
        };
        let realized_net_rotation_gain_bps = if total_priced_realized_gain_notional_usd > 0.0 {
            total_weighted_realized_gain / total_priced_realized_gain_notional_usd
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
            total_challengers_filled,
            total_priority_windows_expired,
            total_captured_challenger_notional_usd,
            realized_challenger_entry_edge_bps,
            realized_net_rotation_gain_bps,
            pairs,
        })
    }
}
