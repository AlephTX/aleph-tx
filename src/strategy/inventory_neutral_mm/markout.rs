//! Realized adverse selection from fill markouts.
//!
//! A maker fill's markout is the fair-value move `horizon` after the fill,
//! signed so positive means the fill earned edge (bought below / sold above
//! later fair value). A persistently negative EWMA indicates informed flow,
//! so quotes may widen. The multiplier is >= 1 and never tightens quotes.
//!
//! Timing: `FillPrint::at` is the local time the fill event was applied, not
//! the exchange's trade time. A fill is marked against the first fresh fair
//! value observed in `[horizon, horizon + tolerance]` after that; samples
//! first seen later are dropped and counted as expired, so a stall cannot pass
//! a 60 s move off as a 5 s markout (or a 600 ms move off as a 100 ms markout).
//! Equal-weighted (`ewma_bps`) and notional-weighted (`notional_ewma_bps`)
//! markouts are tracked side by side without heap allocation, and spread
//! widening takes the more conservative of the two once warm.

use crate::order_tracker::{FillPrint, OrderSide, OrderTracker, RECENT_FILLS};
use std::time::Duration;
use tokio::time::Instant;

/// Pending fills awaiting their horizon. Fixed so the hot path never allocates.
const PENDING: usize = 64;
/// Multi-horizon markout curve horizons (seconds) for S9-2 quantile quote floors.
pub(crate) const CURVE_HORIZONS_SECS: [f64; 4] = [1.0, 5.0, 30.0, 60.0];
/// Fixed circular buffer length per (side, horizon) for zero-allocation empirical quantiles.
const CURVE_RING: usize = 32;
/// Fills marked before the estimate influences quotes.
const MIN_SAMPLES: u32 = 8;
/// Upper bound on the spread multiplier from markouts.
pub(super) const MAX_MARKOUT_SPREAD_MULT: f64 = 1.5;
/// Lateness tolerated beyond horizons >= 1 s, as a fraction of the horizon.
const LATE_TOLERANCE_FRACTION: f64 = 0.2;
/// Minimum absolute lateness tolerance for horizons >= 1 s, covering the poll cadence.
const MIN_LATE_TOLERANCE: Duration = Duration::from_millis(500);
/// Lateness tolerated beyond sub-second horizons (< 1 s), as a fraction of the horizon.
const SUBSECOND_LATE_TOLERANCE_FRACTION: f64 = 0.5;
/// Minimum absolute lateness tolerance for sub-second horizons (< 1 s).
const MIN_SUBSECOND_LATE_TOLERANCE: Duration = Duration::from_millis(25);

fn horizon_tolerance(horizon: Duration) -> Duration {
    if horizon >= Duration::from_secs(1) {
        horizon
            .mul_f64(LATE_TOLERANCE_FRACTION)
            .max(MIN_LATE_TOLERANCE)
    } else {
        horizon
            .mul_f64(SUBSECOND_LATE_TOLERANCE_FRACTION)
            .max(MIN_SUBSECOND_LATE_TOLERANCE)
    }
}

/// Sample accounting for observability; monotonic over the session.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct MarkoutStats {
    /// Fills marked within the horizon tolerance.
    pub marked: u64,
    /// Fills first observable after the tolerance; dropped.
    pub expired: u64,
    /// Fills evicted from a full pending queue before marking.
    pub overwritten: u64,
    /// Fills that left the tracker's ring before being read.
    pub missed: u64,
    /// Lateness of the most recent marked sample beyond the horizon (ms).
    pub last_delay_ms: f64,
    /// Bias-corrected equal-weighted EWMA markout in bps, once warm.
    pub ewma_bps: Option<f64>,
    /// Notional-weighted EWMA markout in bps, once warm.
    pub notional_ewma_bps: Option<f64>,
    /// Cumulative USD notional (`size * price`) of marked fills.
    pub marked_notional_usd: f64,
}

/// Multi-horizon markout diagnostics snapshot across `[1s, 5s, 30s, 60s]`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct MultiHorizonMarkoutSnapshot {
    pub horizons_secs: [f64; 4],
    pub ewma_bps: [Option<f64>; 4],
    pub median_bps: [Option<f64>; 4],
    pub samples: [u32; 4],
}

#[derive(Clone, Copy)]
struct CurvePending {
    print: FillPrint,
    marked_mask: u8,
}

#[derive(Clone, Copy)]
struct HorizonRing {
    samples: [f64; CURVE_RING],
    head: usize,
    len: usize,
    mean: FillMean,
    updated_at: Option<Instant>,
}

impl Default for HorizonRing {
    fn default() -> Self {
        Self {
            samples: [0.0; CURVE_RING],
            head: 0,
            len: 0,
            mean: FillMean::default(),
            updated_at: None,
        }
    }
}

impl HorizonRing {
    fn reset(&mut self) {
        self.head = 0;
        self.len = 0;
        self.mean = FillMean::default();
        self.updated_at = None;
    }

    fn record(&mut self, bps: f64, alpha: f64, now: Instant, max_age: Option<Duration>) {
        if !bps.is_finite() {
            return;
        }
        if let Some(limit) = max_age
            && self
                .updated_at
                .is_some_and(|at| now.saturating_duration_since(at) > limit)
        {
            self.reset();
        }
        self.samples[self.head] = bps;
        self.head = (self.head + 1) % CURVE_RING;
        if self.len < CURVE_RING {
            self.len += 1;
        }
        self.mean.record(bps, alpha);
        self.updated_at = Some(now);
    }

    fn quantile(&self, now: Instant, p: f64, max_age: Option<Duration>) -> Option<f64> {
        if self.len < MIN_SAMPLES as usize || !p.is_finite() {
            return None;
        }
        if let Some(limit) = max_age {
            let at = self.updated_at?;
            if now.saturating_duration_since(at) > limit {
                return None;
            }
        }
        let mut scratch = [0.0_f64; CURVE_RING];
        scratch[..self.len].copy_from_slice(&self.samples[..self.len]);
        scratch[..self.len].sort_by(f64::total_cmp);
        let pos = p.clamp(0.0, 1.0) * ((self.len - 1) as f64);
        let lo = pos.floor() as usize;
        let hi = pos.ceil() as usize;
        let frac = pos - (lo as f64);
        Some(scratch[lo] + frac * (scratch[hi] - scratch[lo]))
    }

    fn median_unexpired(&self) -> Option<f64> {
        if self.len < MIN_SAMPLES as usize {
            return None;
        }
        let mut scratch = [0.0_f64; CURVE_RING];
        scratch[..self.len].copy_from_slice(&self.samples[..self.len]);
        scratch[..self.len].sort_by(f64::total_cmp);
        let mid = self.len - 1;
        Some(0.5 * (scratch[mid / 2] + scratch[mid.div_ceil(2)]))
    }
}

#[derive(Clone, Copy)]
struct Pending {
    print: FillPrint,
}

#[derive(Clone, Copy, Default)]
struct FillMean {
    weighted_bps: f64,
    weight: f64,
    samples: u32,
}

impl FillMean {
    fn record(&mut self, bps: f64, alpha: f64) {
        self.weighted_bps += alpha * (bps - self.weighted_bps);
        self.weight += alpha * (1.0 - self.weight);
        self.samples = self.samples.saturating_add(1);
    }

    fn average(self) -> Option<f64> {
        (self.samples >= MIN_SAMPLES && self.weight > 0.0).then(|| self.weighted_bps / self.weight)
    }
}

#[derive(Clone, Copy, Default)]
struct NotionalFillMean {
    weighted_notional_bps: f64,
    weighted_notional: f64,
    samples: u32,
}

impl NotionalFillMean {
    fn record(&mut self, notional: f64, bps: f64, alpha: f64) {
        if !(notional.is_finite() && notional > 0.0 && bps.is_finite()) {
            return;
        }
        self.weighted_notional_bps =
            (1.0 - alpha) * self.weighted_notional_bps + alpha * notional * bps;
        self.weighted_notional = (1.0 - alpha) * self.weighted_notional + alpha * notional;
        self.samples = self.samples.saturating_add(1);
    }

    fn average(self) -> Option<f64> {
        (self.samples >= MIN_SAMPLES && self.weighted_notional > 0.0)
            .then(|| self.weighted_notional_bps / self.weighted_notional)
    }
}

struct SideSamples {
    means: [FillMean; 2],
    updated_at: [Option<Instant>; 2],
    max_age: Duration,
}

pub(super) struct MarkoutTracker {
    horizon: Duration,
    tolerance: Duration,
    alpha: f64,
    threshold_bps: f64,
    pending: [Option<Pending>; PENDING],
    last_sequence: u64,
    mean: FillMean,
    notional_mean: NotionalFillMean,
    sides: Option<SideSamples>,
    stats: MarkoutStats,
    curve_horizons: [Duration; 4],
    curve_tolerances: [Duration; 4],
    curve_pending: [Option<CurvePending>; PENDING],
    side_curves: [[HorizonRing; 4]; 2],
    overall_curves: [HorizonRing; 4],
}

impl MarkoutTracker {
    /// `halflife_fills` sets the EWMA memory in fills; `threshold_bps` is the
    /// tolerated average markout (e.g. -1.0) before widening starts.
    pub(super) fn new(horizon_secs: f64, halflife_fills: f64, threshold_bps: f64) -> Self {
        let horizon = Duration::from_secs_f64(horizon_secs.max(0.1));
        let curve_horizons = CURVE_HORIZONS_SECS.map(Duration::from_secs_f64);
        let curve_tolerances = curve_horizons.map(horizon_tolerance);
        Self {
            horizon,
            tolerance: horizon_tolerance(horizon),
            alpha: 1.0 - 0.5_f64.powf(1.0 / halflife_fills.max(1.0)),
            threshold_bps,
            pending: [None; PENDING],
            last_sequence: 0,
            mean: FillMean::default(),
            notional_mean: NotionalFillMean::default(),
            sides: None,
            stats: MarkoutStats::default(),
            curve_horizons,
            curve_tolerances,
            curve_pending: [None; PENDING],
            side_curves: [[HorizonRing::default(); 4]; 2],
            overall_curves: [HorizonRing::default(); 4],
        }
    }

    pub(super) fn with_side_samples(mut self, max_age: Option<Duration>) -> Self {
        self.sides = max_age.map(|max_age| SideSamples {
            means: [FillMean::default(); 2],
            updated_at: [None; 2],
            max_age,
        });
        self
    }

    /// Pull new fills from the tracker and mark those whose horizon has come.
    /// `fair` must be a fresh fair value observed at `now`; pass NaN when none
    /// is available so due fills can still expire instead of waiting.
    pub(super) fn update(&mut self, tracker: &OrderTracker, fair: f64, now: Instant) {
        let latest = tracker.total_fill_stats().0;
        // Fills older than the ring are gone; skip ahead instead of stalling.
        let oldest_retained = latest.saturating_sub(RECENT_FILLS as u64 - 1);
        let next = self.last_sequence.saturating_add(1);
        if next < oldest_retained {
            self.stats.missed += oldest_retained - next;
        }
        for sequence in next.max(oldest_retained)..=latest {
            match tracker.fill_at(sequence) {
                Some(print) => self.enqueue(print),
                None => self.stats.missed += 1,
            }
        }
        self.last_sequence = self.last_sequence.max(latest);
        let fair_valid = fair.is_finite() && fair > 0.0;
        for index in 0..PENDING {
            let Some(entry) = self.pending[index] else {
                continue;
            };
            let age = now.saturating_duration_since(entry.print.at);
            if age < self.horizon {
                continue;
            }
            let late = age - self.horizon;
            if late > self.tolerance {
                self.pending[index] = None;
                self.stats.expired += 1;
                continue;
            }
            if !fair_valid {
                continue; // wait within tolerance for a fresh fair value
            }
            self.pending[index] = None;
            match markout_bps(entry.print, fair) {
                Some(bps) => {
                    self.record(bps);
                    if entry.print.size.is_finite() && entry.print.size > 0.0 {
                        let notional = entry.print.size * entry.print.price;
                        if notional.is_finite() && notional > 0.0 {
                            self.notional_mean.record(notional, bps, self.alpha);
                            self.stats.marked_notional_usd += notional;
                        }
                    }
                    if let Some(sides) = &mut self.sides {
                        let i = usize::from(entry.print.side == OrderSide::Sell);
                        if sides.updated_at[i]
                            .is_some_and(|at| now.saturating_duration_since(at) > sides.max_age)
                        {
                            sides.means[i] = FillMean::default();
                        }
                        sides.means[i].record(bps, self.alpha);
                        sides.updated_at[i] = Some(now);
                    }
                    self.stats.marked += 1;
                    self.stats.last_delay_ms = late.as_secs_f64() * 1000.0;
                }
                None => self.stats.expired += 1,
            }
        }
        let side_max_age = self.sides.as_ref().map(|s| s.max_age);
        for slot in &mut self.curve_pending {
            let Some(mut entry) = *slot else {
                continue;
            };
            let age = now.saturating_duration_since(entry.print.at);
            for h in 0..4 {
                let bit = 1u8 << h;
                if entry.marked_mask & bit != 0 || age < self.curve_horizons[h] {
                    continue;
                }
                let late = age - self.curve_horizons[h];
                if late > self.curve_tolerances[h] {
                    entry.marked_mask |= bit;
                    continue;
                }
                if !fair_valid {
                    continue;
                }
                if let Some(bps) = markout_bps(entry.print, fair) {
                    let side_idx = usize::from(entry.print.side == OrderSide::Sell);
                    self.side_curves[side_idx][h].record(bps, self.alpha, now, side_max_age);
                    self.overall_curves[h].record(bps, self.alpha, now, None);
                }
                entry.marked_mask |= bit;
            }
            *slot = if entry.marked_mask == 0b1111 {
                None
            } else {
                Some(entry)
            };
        }
        self.stats.ewma_bps = self.ewma_bps();
        self.stats.notional_ewma_bps = self.notional_ewma_bps();
    }

    pub(crate) fn stats(&self) -> MarkoutStats {
        self.stats
    }

    fn enqueue(&mut self, print: FillPrint) {
        if !(print.price.is_finite() && print.price > 0.0) {
            return;
        }
        // Prefer a free slot; under a fill burst replace the oldest pending fill.
        let mut target = 0;
        let mut oldest = u64::MAX;
        for (index, slot) in self.pending.iter().enumerate() {
            match slot {
                None => {
                    target = index;
                    break;
                }
                Some(entry) if entry.print.sequence < oldest => {
                    oldest = entry.print.sequence;
                    target = index;
                }
                Some(_) => {}
            }
        }
        if self.pending[target].is_some() {
            self.stats.overwritten += 1;
        }
        self.pending[target] = Some(Pending { print });

        let mut curve_target = 0;
        let mut curve_oldest = u64::MAX;
        for (index, slot) in self.curve_pending.iter().enumerate() {
            match slot {
                None => {
                    curve_target = index;
                    break;
                }
                Some(entry) if entry.print.sequence < curve_oldest => {
                    curve_oldest = entry.print.sequence;
                    curve_target = index;
                }
                Some(_) => {}
            }
        }
        self.curve_pending[curve_target] = Some(CurvePending {
            print,
            marked_mask: 0,
        });
    }

    fn record(&mut self, bps: f64) {
        self.mean.record(bps, self.alpha);
    }

    /// Bias-corrected average markout once enough fills have been marked.
    pub(super) fn ewma_bps(&self) -> Option<f64> {
        self.mean.average()
    }

    /// Notional-weighted average markout once enough fills have been marked.
    pub(super) fn notional_ewma_bps(&self) -> Option<f64> {
        self.notional_mean.average()
    }

    pub(super) fn side_reserve_bps(
        &self,
        now: Instant,
        gross_target_bps: f64,
        max_widen_bps: f64,
    ) -> [f64; 2] {
        let Some(sides) = &self.sides else {
            return [0.0; 2];
        };
        [0, 1].map(|i| {
            sides.updated_at[i]
                .filter(|at| now.saturating_duration_since(*at) <= sides.max_age)
                .and_then(|_| sides.means[i].average())
                .map_or(0.0, |bps| {
                    (gross_target_bps - bps).clamp(0.0, max_widen_bps)
                })
        })
    }

    /// Maximum empirical adverse quantile loss (positive bps) across `[1s, 5s, 30s, 60s]`
    /// for `[Buy, Sell]` entry sides at quantile `p` (e.g. `0.25` or `0.50`).
    pub(super) fn adverse_quantile_loss_bps(
        &self,
        now: Instant,
        quantile_p: f64,
        max_age: Option<Duration>,
    ) -> [f64; 2] {
        let max_age = max_age.or_else(|| self.sides.as_ref().map(|s| s.max_age));
        [0, 1].map(|side_idx| {
            self.side_curves[side_idx]
                .iter()
                .filter_map(|ring| ring.quantile(now, quantile_p, max_age))
                .map(|q_bps| (-q_bps).max(0.0))
                .fold(0.0_f64, f64::max)
        })
    }

    /// Per-horizon EWMA and median markouts across `[1s, 5s, 30s, 60s]`.
    #[allow(dead_code)]
    pub(crate) fn curve_snapshot(&self) -> MultiHorizonMarkoutSnapshot {
        let mut ewma_bps = [None; 4];
        let mut median_bps = [None; 4];
        let mut samples = [0; 4];
        for h in 0..4 {
            ewma_bps[h] = self.overall_curves[h].mean.average();
            median_bps[h] = self.overall_curves[h].median_unexpired();
            samples[h] = self.overall_curves[h].mean.samples;
        }
        MultiHorizonMarkoutSnapshot {
            horizons_secs: CURVE_HORIZONS_SECS,
            ewma_bps,
            median_bps,
            samples,
        }
    }

    /// Spread multiplier in [1, MAX_MARKOUT_SPREAD_MULT]: +10% per bp of
    /// average markout below the threshold, using the more conservative of
    /// equal-weighted and notional-weighted markouts when both are warm.
    pub(super) fn spread_multiplier(&self) -> f64 {
        let conservative_bps = match (self.ewma_bps(), self.notional_ewma_bps()) {
            (Some(eq), Some(notional)) => Some(eq.min(notional)),
            (Some(eq), None) => Some(eq),
            (None, Some(notional)) => Some(notional),
            (None, None) => None,
        };
        match conservative_bps {
            Some(bps) if bps < self.threshold_bps => {
                (1.0 + 0.1 * (self.threshold_bps - bps)).min(MAX_MARKOUT_SPREAD_MULT)
            }
            _ => 1.0,
        }
    }
}

/// Signed markout in bps; positive means the fill earned edge.
fn markout_bps(print: FillPrint, fair: f64) -> Option<f64> {
    let raw = (fair / print.price - 1.0) * 10_000.0;
    let signed = match print.side {
        OrderSide::Buy => raw,
        OrderSide::Sell => -raw,
    };
    signed.is_finite().then_some(signed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print(sequence: u64, side: OrderSide, price: f64, at: Instant) -> FillPrint {
        FillPrint {
            sequence,
            side,
            price,
            size: 0.01,
            at,
        }
    }

    #[test]
    fn markout_sign_rewards_edge_and_penalizes_adverse_moves() {
        let now = Instant::now();
        // Bought at 100, fair later 101: +100 bps edge.
        assert!(
            (markout_bps(print(1, OrderSide::Buy, 100.0, now), 101.0).unwrap() - 100.0).abs()
                < 1e-9
        );
        // Sold at 100, fair later 101: -100 bps (picked off).
        assert!(
            (markout_bps(print(1, OrderSide::Sell, 100.0, now), 101.0).unwrap() + 100.0).abs()
                < 1e-9
        );
    }

    #[test]
    fn only_widens_after_enough_adverse_samples() {
        let start = Instant::now();
        let mut tracker = MarkoutTracker::new(5.0, 20.0, -1.0);
        for sequence in 1..=u64::from(MIN_SAMPLES) {
            tracker.enqueue(print(sequence, OrderSide::Sell, 2000.0, start));
        }
        let fair = 2000.0 * 1.0003; // price rose 3 bps after every sell
        let tracker_state = OrderTracker::new(); // no new fills to pull
        // Before the horizon nothing is marked.
        tracker.update(&tracker_state, fair, start + Duration::from_secs(1));
        assert_eq!(tracker.ewma_bps(), None);
        assert_eq!(tracker.spread_multiplier(), 1.0);
        // After the horizon every pending sell is marked adverse.
        tracker.update(&tracker_state, fair, start + Duration::from_secs(6));
        assert!(tracker.ewma_bps().unwrap() < -1.0);
        let mult = tracker.spread_multiplier();
        assert!(mult > 1.0 && mult <= MAX_MARKOUT_SPREAD_MULT);
    }

    #[test]
    fn favourable_markouts_never_tighten() {
        let mut favourable = MarkoutTracker::new(5.0, 20.0, -1.0);
        for _ in 0..MIN_SAMPLES {
            favourable.record(5.0);
        }
        assert!((favourable.ewma_bps().unwrap() - 5.0).abs() < 1e-9);
        assert_eq!(favourable.spread_multiplier(), 1.0);

        let mut toxic = MarkoutTracker::new(5.0, 20.0, -1.0);
        for _ in 0..MIN_SAMPLES {
            toxic.record(-100.0);
        }
        assert_eq!(toxic.spread_multiplier(), MAX_MARKOUT_SPREAD_MULT);
    }

    #[test]
    fn directional_reserve_requires_fresh_samples_for_each_side() {
        let start = Instant::now();
        let mut marks =
            MarkoutTracker::new(5.0, 20.0, -1.0).with_side_samples(Some(Duration::from_secs(20)));
        for sequence in 1..=u64::from(MIN_SAMPLES) {
            marks.enqueue(print(sequence, OrderSide::Buy, 100.0, start));
            marks.enqueue(print(sequence + 20, OrderSide::Sell, 100.0, start));
        }
        let orders = OrderTracker::new();
        let due = start + Duration::from_secs(5);
        marks.update(&orders, 100.02, due);
        assert_eq!(marks.side_reserve_bps(due, 1.0, 2.0), [0.0, 2.0]);
        let expired = due + Duration::from_secs(21);
        assert_eq!(marks.side_reserve_bps(expired, 1.0, 2.0), [0.0; 2]);
        marks.enqueue(print(60, OrderSide::Sell, 100.0, expired));
        let next = expired + Duration::from_secs(5);
        marks.update(&orders, 100.02, next);
        assert_eq!(marks.side_reserve_bps(next, 1.0, 2.0), [0.0; 2]);
    }

    #[test]
    fn full_pending_queue_replaces_the_oldest_fill() {
        let now = Instant::now();
        let mut tracker = MarkoutTracker::new(5.0, 20.0, -1.0);
        for sequence in 1..=(PENDING as u64 + 3) {
            tracker.enqueue(print(sequence, OrderSide::Buy, 100.0, now));
        }
        let mut kept: Vec<u64> = tracker
            .pending
            .iter()
            .flatten()
            .map(|p| p.print.sequence)
            .collect();
        kept.sort_unstable();
        assert_eq!(kept.len(), PENDING);
        assert_eq!(kept[0], 4);
        assert_eq!(*kept.last().unwrap(), PENDING as u64 + 3);
    }

    /// Real tracker path: OrderCreated + OrderFilled through apply_event.
    #[allow(clippy::too_many_arguments)]
    fn apply_fill(
        tracker: &OrderTracker,
        coid: i64,
        side: OrderSide,
        price: f64,
        size: f64,
        remaining: f64,
        trade_id: u64,
        sequence: u64,
    ) {
        use crate::types::{OrderCreatedV2Params, OrderFilledV2Params, ShmPrivateEventV2};
        let exchange_id = 50_000 + coid as u64;
        let is_ask = side == OrderSide::Sell;
        if tracker.get_order_index(coid).is_none() {
            tracker.start_tracking(coid, side, price, size + remaining);
            let created = ShmPrivateEventV2::order_created_with(OrderCreatedV2Params {
                sequence,
                exchange_id: 2,
                symbol_id: 0,
                exchange_order_id: exchange_id,
                client_order_id: coid,
                order_index: coid,
                price,
                size: size + remaining,
                is_ask,
                timestamp_ns: 0,
            });
            tracker.apply_event(&created).unwrap();
        }
        let fill = ShmPrivateEventV2::order_filled_with(OrderFilledV2Params {
            sequence: sequence + 1,
            exchange_id: 2,
            symbol_id: 0,
            exchange_order_id: exchange_id,
            client_order_id: coid,
            order_index: coid,
            fill_price: price,
            fill_size: size,
            remaining_size: remaining,
            fee_paid: 0.0,
            is_ask,
            timestamp_ns: 0,
            trade_id,
        });
        tracker.apply_event(&fill).unwrap();
    }

    #[test]
    fn stalled_fair_value_expires_instead_of_counting_as_horizon_markout() {
        let tracker = OrderTracker::new();
        let mut markout = MarkoutTracker::new(5.0, 20.0, -1.0);
        let start = Instant::now();
        apply_fill(&tracker, 1, OrderSide::Sell, 2000.0, 0.01, 0.0, 1, 1);
        // No fresh fair value for 60 s (NaN), then a large move arrives.
        markout.update(&tracker, f64::NAN, start);
        markout.update(&tracker, f64::NAN, start + Duration::from_secs(5));
        markout.update(&tracker, 2100.0, start + Duration::from_secs(60));
        let stats = markout.stats();
        assert_eq!((stats.marked, stats.expired), (0, 1));
        assert_eq!(markout.ewma_bps(), None);
    }

    #[test]
    fn due_fill_waits_within_tolerance_for_fresh_fair_value() {
        let tracker = OrderTracker::new();
        let mut markout = MarkoutTracker::new(5.0, 20.0, -1.0);
        apply_fill(&tracker, 1, OrderSide::Buy, 2000.0, 0.01, 0.0, 1, 1);
        // Fill time is the local apply time recorded by the tracker.
        let at = tracker.fill_at(1).unwrap().at;
        markout.update(&tracker, f64::NAN, at + Duration::from_millis(5_200));
        assert_eq!(markout.stats().marked, 0);
        // 0.8 s late is within the max(20% of 5 s, 0.5 s) = 1 s tolerance.
        markout.update(&tracker, 2001.0, at + Duration::from_millis(5_800));
        let stats = markout.stats();
        assert_eq!((stats.marked, stats.expired), (1, 0));
        assert!((stats.last_delay_ms - 800.0).abs() < 1.0);
    }

    #[test]
    fn tracker_ring_overrun_and_full_pending_queue_are_counted() {
        let tracker = OrderTracker::new();
        let mut markout = MarkoutTracker::new(5.0, 20.0, -1.0);
        // More fills than the tracker ring retains before the first update.
        let total = RECENT_FILLS as u64 + 10;
        for coid in 1..=total {
            apply_fill(
                &tracker,
                coid as i64,
                OrderSide::Buy,
                2000.0,
                0.01,
                0.0,
                coid,
                coid * 2,
            );
        }
        markout.update(&tracker, 2000.0, Instant::now());
        let stats = markout.stats();
        assert_eq!(stats.missed, 10);
        // RECENT_FILLS were read, PENDING kept, the rest overwritten.
        assert_eq!(stats.overwritten, RECENT_FILLS as u64 - PENDING as u64);
        assert_eq!(markout.pending.iter().flatten().count(), PENDING);
    }

    #[test]
    fn duplicate_and_partial_fills_are_counted_once_each() {
        let tracker = OrderTracker::new();
        let mut markout = MarkoutTracker::new(5.0, 20.0, -1.0);
        // Two partial fills of one order, then a retransmitted duplicate.
        apply_fill(&tracker, 7, OrderSide::Sell, 2000.0, 0.01, 0.01, 701, 1);
        apply_fill(&tracker, 7, OrderSide::Sell, 2000.0, 0.01, 0.0, 702, 3);
        apply_fill(&tracker, 7, OrderSide::Sell, 2000.0, 0.01, 0.0, 702, 5);
        assert_eq!(tracker.total_fill_stats().0, 2);
        let at = tracker.fill_at(2).unwrap().at;
        markout.update(&tracker, f64::NAN, at);
        markout.update(&tracker, 2000.0, at + Duration::from_secs(5));
        assert_eq!(markout.stats().marked, 2);
    }

    #[test]
    fn recovery_after_outage_marks_only_fills_still_within_tolerance() {
        // During a feed outage the strategy loop does not call update; on
        // recovery the first fresh fair value marks what is still in window.
        let tracker = OrderTracker::new();
        let mut markout = MarkoutTracker::new(5.0, 20.0, -1.0);
        let t0 = Instant::now();
        markout.enqueue(print(1, OrderSide::Buy, 2000.0, t0));
        markout.enqueue(print(
            2,
            OrderSide::Buy,
            2000.0,
            t0 + Duration::from_secs(25),
        ));
        markout.update(&tracker, 2002.0, t0 + Duration::from_millis(30_500));
        let stats = markout.stats();
        // Fill 1 is 25.5 s late and dropped; fill 2 is 0.5 s late and marked.
        assert_eq!((stats.marked, stats.expired), (1, 1));
        assert!((stats.last_delay_ms - 500.0).abs() < 1.0);
    }

    #[test]
    fn notional_weighted_markout_reverses_sign_and_widens_after_large_adverse_sweep() {
        // Vertox §3.1: 9 small 1-unit fills at +1.0 bps followed by 1 large
        // 100-unit sweep at -3.0 bps leave equal-weighted EWMA positive while
        // notional-weighted EWMA is strongly negative and triggers widening.
        let orders = OrderTracker::new();
        let mut markout = MarkoutTracker::new(5.0, 20.0, -1.0);
        let t0 = Instant::now();
        for seq in 1..=9 {
            markout.enqueue(FillPrint {
                sequence: seq,
                side: OrderSide::Buy,
                price: 2000.0,
                size: 1.0,
                at: t0,
            });
        }
        // Bought at 2000.0, fair 2000.2 -> +1.0 bps on each 1-unit fill.
        markout.update(&orders, 2000.2, t0 + Duration::from_secs(5));
        assert_eq!(markout.spread_multiplier(), 1.0);

        let t1 = t0 + Duration::from_secs(6);
        markout.enqueue(FillPrint {
            sequence: 10,
            side: OrderSide::Buy,
            price: 2000.0,
            size: 100.0,
            at: t1,
        });
        // Bought 100 units at 2000.0, fair 1999.4 -> -3.0 bps on $200k notional.
        markout.update(&orders, 1999.4, t1 + Duration::from_secs(5));

        let stats = markout.stats();
        assert_eq!((stats.marked, stats.expired), (10, 0));
        assert!((stats.marked_notional_usd - 218_000.0).abs() < 1e-6);
        let eq_bps = stats.ewma_bps.expect("equal-weighted EWMA warm");
        let notional_bps = stats.notional_ewma_bps.expect("notional EWMA warm");
        assert!(
            eq_bps > 0.0,
            "equal-weighted EWMA must remain positive, got {eq_bps}"
        );
        assert!(
            notional_bps < -2.0,
            "notional-weighted EWMA must be < -2.0 bps, got {notional_bps}"
        );
        assert_eq!(markout.notional_ewma_bps(), Some(notional_bps));
        assert!(
            markout.spread_multiplier() > 1.0,
            "spread multiplier must widen on large notional pick-off"
        );
    }

    #[test]
    fn subsecond_horizon_caps_late_tolerance_proportionally() {
        let orders = OrderTracker::new();
        let mut markout = MarkoutTracker::new(0.1, 20.0, -1.0);
        assert_eq!(markout.tolerance, Duration::from_millis(50));

        let t0 = Instant::now();
        markout.enqueue(print(1, OrderSide::Buy, 2000.0, t0));
        // At +140 ms (40 ms late <= 50 ms tolerance), sample is accepted.
        markout.update(&orders, 2000.2, t0 + Duration::from_millis(140));
        let stats = markout.stats();
        assert_eq!((stats.marked, stats.expired), (1, 0));
        assert!((stats.last_delay_ms - 40.0).abs() < 1e-6);

        let t1 = t0 + Duration::from_secs(1);
        markout.enqueue(print(2, OrderSide::Buy, 2000.0, t1));
        // At +250 ms (150 ms late > 50 ms tolerance), stale sample expires.
        markout.update(&orders, 2000.2, t1 + Duration::from_millis(250));
        let stats = markout.stats();
        assert_eq!((stats.marked, stats.expired), (1, 1));

        // 250 ms horizon scales tolerance to 125 ms; >= 1 s retains 500 ms floor.
        assert_eq!(
            MarkoutTracker::new(0.25, 20.0, -1.0).tolerance,
            Duration::from_millis(125)
        );
        assert_eq!(
            MarkoutTracker::new(1.0, 20.0, -1.0).tolerance,
            Duration::from_millis(500)
        );
    }

    #[test]
    fn multi_horizon_curve_and_adverse_quantile_drive_side_loss_without_allocating() {
        let start = Instant::now();
        let mut markout =
            MarkoutTracker::new(5.0, 20.0, -1.0).with_side_samples(Some(Duration::from_secs(120)));
        let orders = OrderTracker::new();
        for seq in 1..=u64::from(MIN_SAMPLES) {
            markout.enqueue(print(seq, OrderSide::Buy, 1000.0, start));
            markout.enqueue(print(seq + 100, OrderSide::Sell, 1000.0, start));
        }
        // At +1s: buys dropped -1.0 bps (999.9), sells earned +1.0 bps.
        markout.update(&orders, 999.9, start + Duration::from_secs(1));
        let losses_1s =
            markout.adverse_quantile_loss_bps(start + Duration::from_secs(1), 0.5, None);
        assert!((losses_1s[0] - 1.0).abs() < 1e-9, "got {:?}", losses_1s);
        assert_eq!(losses_1s[1], 0.0);
        // At +30s: buys deteriorated to -4.5 bps (999.55), dominating the 1s curve!
        markout.update(&orders, 999.55, start + Duration::from_secs(30));
        let curve = markout.curve_snapshot();
        assert_eq!(curve.horizons_secs, CURVE_HORIZONS_SECS);
        assert!(curve.median_bps[0].is_some() && curve.median_bps[2].is_some());
        let losses = markout.adverse_quantile_loss_bps(start + Duration::from_secs(30), 0.5, None);
        assert!(
            (losses[0] - 4.5).abs() < 1e-6,
            "expected 4.5 bps buy adverse loss, got {losses:?}"
        );
        assert_eq!(
            losses[1], 0.0,
            "sell fills earned positive markout, loss must stay 0"
        );
        // Expiration past 120s max_age returns zero stale quantile loss.
        assert_eq!(
            markout.adverse_quantile_loss_bps(start + Duration::from_secs(200), 0.5, None),
            [0.0, 0.0]
        );
    }
}
