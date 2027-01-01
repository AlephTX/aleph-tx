//! Zero-allocation fail-closed concurrent open-slot caps (`max_open_pairs` &
//! `max_open_slots_per_venue`) and sibling budget snapshots shared across live,
//! shadow, ranking, and cap-rotation admission paths.

use super::telemetry::VirtualSweepOverlay;
use crate::runtime::venue_port::{VenueKind, VenuePort};
use crate::strategy::pair_basis::{PairBasisCoordinator, SlotValuation};
use anyhow::{Result, ensure};
use std::collections::BTreeMap;

/// Number of canonical [`VenueKind`] variants backed by the stack-allocated slot cap table.
pub const VENUE_SLOT_CAP_LEN: usize = 9;

pub(crate) const fn venue_index(venue: VenueKind) -> usize {
    match venue {
        VenueKind::Hyperliquid => 0,
        VenueKind::TradeXyz => 1,
        VenueKind::Entropy => 2,
        VenueKind::Arcus => 3,
        VenueKind::Bulk => 4,
        VenueKind::Lighter => 5,
        VenueKind::LighterRobinhood => 6,
        VenueKind::Extended => 7,
        VenueKind::Binance => 8,
    }
}

pub(crate) fn venue_index_from_str(venue: &str) -> Option<usize> {
    match venue {
        "hyperliquid" => Some(0),
        "trade_xyz" => Some(1),
        "entropy" => Some(2),
        "arcus" => Some(3),
        "bulk" => Some(4),
        "lighter" => Some(5),
        "lighter_robinhood" => Some(6),
        "extended" => Some(7),
        "binance" => Some(8),
        _ => None,
    }
}

/// Zero-allocation fail-closed concurrent open-slot caps across the portfolio and per venue.
///
/// Enforced strictly on new entry admissions (`sibling_open + 1 > cap`); exits, reductions,
/// hedges, passive exits, and emergency unwinds are always exempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortfolioSlotCaps {
    pub max_open_pairs: Option<usize>,
    pub per_venue: [Option<usize>; VENUE_SLOT_CAP_LEN],
}

impl PortfolioSlotCaps {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        if self.max_open_pairs.is_some() {
            return false;
        }
        let mut idx = 0;
        while idx < VENUE_SLOT_CAP_LEN {
            if self.per_venue[idx].is_some() {
                return false;
            }
            idx += 1;
        }
        true
    }

    #[must_use]
    pub const fn with_max_open_pairs(mut self, max: usize) -> Self {
        self.max_open_pairs = Some(max);
        self
    }

    #[must_use]
    pub const fn with_venue_cap(mut self, venue: VenueKind, max: usize) -> Self {
        self.per_venue[venue_index(venue)] = Some(max);
        self
    }

    #[must_use]
    pub const fn venue_cap(&self, venue: VenueKind) -> Option<usize> {
        self.per_venue[venue_index(venue)]
    }

    #[must_use]
    pub fn venue_cap_by_name(&self, venue: &str) -> Option<usize> {
        venue_index_from_str(venue).and_then(|idx| self.per_venue[idx])
    }

    #[must_use]
    pub fn from_config(
        max_open_pairs: Option<usize>,
        per_venue: &BTreeMap<VenueKind, usize>,
    ) -> Self {
        let mut caps = Self {
            max_open_pairs,
            per_venue: [None; VENUE_SLOT_CAP_LEN],
        };
        for (&venue, &limit) in per_venue {
            caps.per_venue[venue_index(venue)] = Some(limit);
        }
        caps
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(max) = self.max_open_pairs {
            ensure!(max >= 1, "max_open_pairs must be >= 1");
        }
        for cap in self.per_venue.into_iter().flatten() {
            ensure!(cap >= 1, "max_open_slots_per_venue values must be >= 1");
        }
        Ok(())
    }

    /// Return a fail-closed block reason if admitting a new entry on a pair with
    /// `(primary_venue, hedge_venue)` would exceed `max_open_pairs` or any configured
    /// per-venue open-slot cap.
    ///
    /// Because `sibling_*` excludes the active slot, post-entry concurrency is always
    /// `sibling_open + 1` for both flat slots and already-open slots scaling up — so
    /// `sibling_open >= cap` blocks both new slots at the ceiling and scale-ins while over cap.
    #[must_use]
    pub fn entry_block_reason(
        &self,
        sibling_open_pairs: usize,
        primary: (&str, usize),
        hedge: (&str, usize),
    ) -> Option<&'static str> {
        if self.is_empty() {
            return None;
        }
        if self
            .max_open_pairs
            .is_some_and(|cap| cap == 0 || sibling_open_pairs >= cap)
        {
            return Some("portfolio_max_open_pairs");
        }
        if self
            .venue_cap_by_name(primary.0)
            .is_some_and(|cap| cap == 0 || primary.1 >= cap)
        {
            return Some("venue_max_open_slots");
        }
        if self
            .venue_cap_by_name(hedge.0)
            .is_some_and(|cap| cap == 0 || hedge.1 >= cap)
        {
            return Some("venue_max_open_slots");
        }
        None
    }
}

/// True iff `coord` currently holds open inventory, unconfirmed pending exposure,
/// or a resting passive exit order and therefore consumes an open-slot budget unit.
pub(crate) fn slot_counts_as_open<P: VenuePort, H: VenuePort>(
    coord: &PairBasisCoordinator<P, H>,
) -> bool {
    coord.has_open_position()
        || coord.has_pending_position_confirmation()
        || coord.has_active_passive_exit()
}

pub(crate) fn apply_shadow_virtual_slot_delta(
    open_pairs_delta: &mut isize,
    venue_open_slots_delta: &mut [isize; VENUE_SLOT_CAP_LEN],
    p_venue: &str,
    h_venue: &str,
    delta: isize,
) {
    *open_pairs_delta += delta;
    if let Some(pi) = venue_index_from_str(p_venue) {
        venue_open_slots_delta[pi] += delta;
    }
    if h_venue != p_venue
        && let Some(hi) = venue_index_from_str(h_venue)
    {
        venue_open_slots_delta[hi] += delta;
    }
}

fn saturating_apply_delta(base: usize, delta: isize) -> usize {
    if delta >= 0 {
        base.saturating_add(delta as usize)
    } else {
        base.saturating_sub(delta.unsigned_abs())
    }
}

/// Sibling-only (excluding `slot_idx`) notional, open-slot count, and valuation-window snapshot
/// so the active slot can fold in its freshly sampled post-book valuation at both decision time
/// and pre-send guard time.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SiblingBudgetSnapshot {
    pub(crate) pending_position_confirmation: bool,
    pub(crate) confirmed_unplanned_residual: bool,
    pub(crate) valuation_window: Option<(u64, u64)>,
    pub(crate) agg_notional: f64,
    pub(crate) primary_venue_open: f64,
    pub(crate) hedge_venue_open: f64,
    pub(crate) open_pairs: usize,
    pub(crate) primary_venue_open_slots: usize,
    pub(crate) hedge_venue_open_slots: usize,
}

impl SiblingBudgetSnapshot {
    #[cfg(test)]
    pub(crate) fn capture<P: VenuePort, H: VenuePort>(
        coords: &[PairBasisCoordinator<P, H>],
        slot_idx: usize,
        primary_venue: &'static str,
        hedge_venue: &'static str,
    ) -> Self {
        Self::capture_with_mode(coords, slot_idx, primary_venue, hedge_venue, false)
    }

    pub(crate) fn capture_with_mode<P: VenuePort, H: VenuePort>(
        coords: &[PairBasisCoordinator<P, H>],
        slot_idx: usize,
        primary_venue: &'static str,
        hedge_venue: &'static str,
        per_leg_venue_open: bool,
    ) -> Self {
        let mut pending_position_confirmation = false;
        let mut confirmed_unplanned_residual = false;
        let mut lo = 0_u64;
        let mut hi = u64::MAX;
        let mut window_ok = true;
        let mut agg = 0.0_f64;
        let mut p_open = 0.0_f64;
        let mut h_open = 0.0_f64;
        let mut open_pairs = 0_usize;
        let mut p_open_slots = 0_usize;
        let mut h_open_slots = 0_usize;
        for (j, c) in coords.iter().enumerate() {
            if j == slot_idx {
                continue;
            }
            if c.has_pending_position_confirmation() {
                pending_position_confirmation = true;
            }
            if c.confirmed_unplanned_residual_since_ms().is_some() {
                confirmed_unplanned_residual = true;
            }
            if window_ok {
                match c.open_valuation_valid_window() {
                    Some((c_lo, c_hi)) => {
                        lo = lo.max(c_lo);
                        hi = hi.min(c_hi);
                        if lo > hi {
                            window_ok = false;
                        }
                    }
                    None => window_ok = false,
                }
            }
            let n = c.open_notional_usd();
            agg += n;
            let cp = c.config().primary.venue.as_str();
            let ch = c.config().hedge.venue.as_str();
            if slot_counts_as_open(c) {
                open_pairs += 1;
                if cp == primary_venue || ch == primary_venue {
                    p_open_slots += 1;
                }
                if cp == hedge_venue || ch == hedge_venue {
                    h_open_slots += 1;
                }
            }
            if per_leg_venue_open {
                if cp == primary_venue {
                    p_open += n;
                }
                if ch == primary_venue {
                    p_open += n;
                }
                if cp == hedge_venue {
                    h_open += n;
                }
                if ch == hedge_venue {
                    h_open += n;
                }
            } else {
                if cp == primary_venue || ch == primary_venue {
                    p_open += n;
                }
                if cp == hedge_venue || ch == hedge_venue {
                    h_open += n;
                }
            }
        }
        Self {
            pending_position_confirmation,
            confirmed_unplanned_residual,
            valuation_window: window_ok.then_some((lo, hi)),
            agg_notional: agg,
            primary_venue_open: p_open,
            hedge_venue_open: h_open,
            open_pairs,
            primary_venue_open_slots: p_open_slots,
            hedge_venue_open_slots: h_open_slots,
        }
    }

    /// Fold an intra-sweep shadow [`VirtualSweepOverlay`] into this sibling snapshot and
    /// return `(extra_primary_margin_usd, extra_hedge_margin_usd)`.
    pub(in crate::runtime::pair_basis_portfolio) fn apply_virtual_overlay(
        &mut self,
        ov: VirtualSweepOverlay<'_>,
        p_venue: &'static str,
        h_venue: &'static str,
    ) -> (f64, f64) {
        self.agg_notional = (self.agg_notional + ov.agg_one_side_usd).max(0.0);
        if let Some(vo) = ov.venue_open {
            self.primary_venue_open =
                (self.primary_venue_open + vo.get(p_venue).copied().unwrap_or(0.0)).max(0.0);
            self.hedge_venue_open =
                (self.hedge_venue_open + vo.get(h_venue).copied().unwrap_or(0.0)).max(0.0);
        }
        self.open_pairs = saturating_apply_delta(self.open_pairs, ov.open_pairs_delta);
        if let Some(vd) = ov.venue_open_slots_delta {
            if let Some(pi) = venue_index_from_str(p_venue) {
                self.primary_venue_open_slots =
                    saturating_apply_delta(self.primary_venue_open_slots, vd[pi]);
            }
            if let Some(hi) = venue_index_from_str(h_venue) {
                self.hedge_venue_open_slots =
                    saturating_apply_delta(self.hedge_venue_open_slots, vd[hi]);
            }
        }
        ov.venue_margin.map_or((0.0, 0.0), |vm| {
            (
                vm.get(p_venue).copied().unwrap_or(0.0),
                vm.get(h_venue).copied().unwrap_or(0.0),
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn with_slot(self, slot_val: SlotValuation) -> (Option<(u64, u64)>, f64, f64, f64) {
        self.with_slot_mode(slot_val, false)
    }

    pub(crate) fn with_slot_mode(
        self,
        slot_val: SlotValuation,
        active_same_venue_per_leg: bool,
    ) -> (Option<(u64, u64)>, f64, f64, f64) {
        let combined_win = match (self.valuation_window, slot_val.valid_window) {
            (Some((a_lo, a_hi)), Some((b_lo, b_hi))) => {
                let lo = a_lo.max(b_lo);
                let hi = a_hi.min(b_hi);
                (lo <= hi).then_some((lo, hi))
            }
            _ => None,
        };
        let leg_mult = if active_same_venue_per_leg { 2.0 } else { 1.0 };
        (
            combined_win,
            self.agg_notional + slot_val.open_notional_usd,
            self.primary_venue_open + leg_mult * slot_val.open_notional_usd,
            self.hedge_venue_open + leg_mult * slot_val.open_notional_usd,
        )
    }
}

#[cfg(test)]
#[path = "pair_basis_portfolio_slot_caps_tests.rs"]
mod tests;
