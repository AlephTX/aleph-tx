//! Reconcile displayed depth and public prints in source time before crediting cancellations,
//! unify `Decimal`/`f64` queue-progression math (`RiskAverse`, `LogProb`, `PowerProb`), and
//! provide empirical latency interpolation (`IntpOrderLatency`) alongside `ConstantLatency`.
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::ops::Sub;
use std::time::Duration;

const NS_PER_MS: u64 = 1_000_000;
const MAX_POWER_EXPONENT: f64 = 10.0;
const MAX_LATENCY_NS: u64 = 60_000 * NS_PER_MS;

/// Depth is market-by-price. A book decrease is ambiguous until the last admissible
/// receipt of a trade from that interval. Overlapping timestamp uncertainty is
/// charged to both intervals, conservatively reducing inferred cancellations.
pub(super) struct ReplayQueueDepth<Q> {
    resume_after: u64,
    anchor: Option<(u64, Q)>,
    books: VecDeque<(u64, Q)>,
    prints: Vec<(u64, Q)>,
}

impl<Q: Copy + Default + PartialOrd + Sub<Output = Q>> ReplayQueueDepth<Q> {
    pub(super) fn new(now: u64) -> Self {
        Self {
            resume_after: now,
            anchor: None,
            books: VecDeque::new(),
            prints: Vec::new(),
        }
    }

    pub(super) fn reset(&mut self, now: u64) {
        *self = Self::new(self.resume_after.max(now));
    }

    pub(super) fn trade(&mut self, source: u64, qty: Q, now: u64, guard: u64, max_age: u64) {
        if let Some((last, _)) = self.books.back().copied().or(self.anchor)
            && now.saturating_sub(last) > max_age
        {
            self.reset(now);
        }
        // A later visibility/feed reset drops stored prints. The next baseline
        // must still come after their entire source-time uncertainty interval.
        self.resume_after = self.resume_after.max(source.saturating_add(guard));
        if self
            .anchor
            .is_some_and(|(at, _)| source.saturating_add(guard) >= at)
        {
            self.prints.push((source, qty));
        }
    }

    pub(super) fn book(
        &mut self,
        source: u64,
        depth: Q,
        now: u64,
        timing: (u64, u64, u64),
        mut cancellation: impl FnMut(Q, Q),
    ) {
        let (guard, grace, max_age) = timing;
        if source > now || now - source > max_age {
            self.reset(now);
            return;
        }
        let last = self.books.back().copied().or(self.anchor);
        if let Some((ts, prior)) = last
            && (source < ts
                || source == ts && depth != prior
                || source.saturating_sub(ts) > max_age)
        {
            self.reset(now);
            return;
        }
        if self.anchor.is_none() {
            if source > self.resume_after {
                self.anchor = Some((source, depth));
            }
            return;
        }
        if last.is_some_and(|(ts, _)| ts < source) {
            self.books.push_back((source, depth));
        }
        while let Some(&(end, after)) = self.books.front() {
            let through = end.saturating_add(guard);
            if now <= through.saturating_add(grace) {
                break;
            }
            self.books.pop_front();
            let (start, before) = self.anchor.replace((end, after)).expect("anchored depth");
            let from = start.saturating_sub(guard);
            let residual = self
                .prints
                .iter()
                .filter(|(stamp, _)| *stamp >= from && *stamp <= through)
                .fold(before, |remaining, &(_, qty)| {
                    if remaining > qty {
                        remaining - qty
                    } else {
                        Q::default()
                    }
                });
            if residual > after {
                cancellation(residual, after);
            }
            self.prints
                .retain(|&(stamp, _)| stamp >= end.saturating_sub(guard));
        }
    }
}

/// Conservative `hftbacktest` queue model: ignores cancellations ahead of the order and
/// advances queue position only on trades at the level (clamping `ahead` to visible depth
/// when the level shrinks below `ahead`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct RiskAverseQueueModel;

/// `hftbacktest`-aligned logarithmic probability queue model with `ln(1 + x)` weighting
/// over normalized queue position `x = ahead / prev_depth` in `[0, 1]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct LogProbQueueModel;

/// `hftbacktest`-aligned power-law probability queue model with `x^n` weighting
/// (`x^n / (x^n + (1 - x)^n)`) over normalized queue position `x = ahead / prev_depth`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct PowerProbQueueModel {
    pub exponent: f64,
}

impl Default for PowerProbQueueModel {
    fn default() -> Self {
        Self { exponent: 1.0 }
    }
}

impl PowerProbQueueModel {
    /// Validate that the power-law exponent is finite and in `(0, 10]`.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.exponent.is_finite() && self.exponent > 0.0 && self.exponent <= MAX_POWER_EXPONENT,
            "invalid PowerProbQueueModel exponent"
        );
        Ok(())
    }
}

/// Unified `hftbacktest` queue sensitivity model selector.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueueModel {
    RiskAverse,
    LogProb,
    PowerProb { exponent: f64 },
}

impl Default for QueueModel {
    fn default() -> Self {
        Self::PowerProb { exponent: 1.0 }
    }
}

impl From<RiskAverseQueueModel> for QueueModel {
    fn from(_: RiskAverseQueueModel) -> Self {
        Self::RiskAverse
    }
}

impl From<LogProbQueueModel> for QueueModel {
    fn from(_: LogProbQueueModel) -> Self {
        Self::LogProb
    }
}

impl From<PowerProbQueueModel> for QueueModel {
    fn from(model: PowerProbQueueModel) -> Self {
        Self::PowerProb {
            exponent: model.exponent,
        }
    }
}

/// Common interface for queue-cancellation weighting models.
pub trait QueueCancelModel {
    /// Fraction `[0, 1]` of net level cancellations attributed ahead of an order at
    /// normalized position `x = ahead / prev_depth` in `[0, 1]`.
    fn cancel_share_ratio(&self, x: f64) -> f64;
}

impl QueueCancelModel for RiskAverseQueueModel {
    fn cancel_share_ratio(&self, _x: f64) -> f64 {
        0.0
    }
}

impl QueueCancelModel for LogProbQueueModel {
    fn cancel_share_ratio(&self, x: f64) -> f64 {
        if !x.is_finite() || x <= 0.0 {
            return 0.0;
        }
        if x >= 1.0 {
            return 1.0;
        }
        let front = (1.0 + x).ln();
        let back = (1.0 + (1.0 - x)).ln();
        let denom = front + back;
        if denom > 0.0 && denom.is_finite() {
            (front / denom).clamp(0.0, 1.0)
        } else {
            x
        }
    }
}

impl QueueCancelModel for PowerProbQueueModel {
    fn cancel_share_ratio(&self, x: f64) -> f64 {
        if !x.is_finite() || x <= 0.0 {
            return 0.0;
        }
        if x >= 1.0 {
            return 1.0;
        }
        let xa = x.powf(self.exponent);
        let one_minus_xa = (1.0 - x).powf(self.exponent);
        let denom = xa + one_minus_xa;
        if denom > 0.0 && denom.is_finite() {
            (xa / denom).clamp(0.0, 1.0)
        } else {
            x
        }
    }
}

impl QueueCancelModel for QueueModel {
    fn cancel_share_ratio(&self, x: f64) -> f64 {
        match *self {
            Self::RiskAverse => RiskAverseQueueModel.cancel_share_ratio(x),
            Self::LogProb => LogProbQueueModel.cancel_share_ratio(x),
            Self::PowerProb { exponent } => PowerProbQueueModel { exponent }.cancel_share_ratio(x),
        }
    }
}

impl QueueModel {
    /// Validate model parameters.
    pub fn validate(&self) -> Result<()> {
        match *self {
            Self::RiskAverse | Self::LogProb => Ok(()),
            Self::PowerProb { exponent } => PowerProbQueueModel { exponent }.validate(),
        }
    }

    /// Stable identifier for telemetry reports.
    pub fn name(&self) -> &'static str {
        match self {
            Self::RiskAverse => "risk_averse",
            Self::LogProb => "log_prob",
            Self::PowerProb { .. } => "power_prob",
        }
    }
}

/// Initial queue quantity ahead of a newly activated order (`f64`).
#[cfg_attr(not(feature = "research-replay"), allow(dead_code))]
pub(super) fn initial_ahead_f64(level_depth: f64, initial_ahead_fraction: f64) -> f64 {
    if level_depth.is_finite() {
        (level_depth * initial_ahead_fraction).max(0.0)
    } else {
        f64::INFINITY
    }
}

/// Initial queue quantity ahead of a newly activated order (`Decimal`).
pub(super) fn initial_ahead_decimal(
    level_depth: Decimal,
    initial_ahead_fraction: Decimal,
) -> Decimal {
    (level_depth * initial_ahead_fraction).max(Decimal::ZERO)
}

/// Cancellation share in `[0, 1]` for `f64` queue depth.
#[cfg_attr(not(feature = "research-replay"), allow(dead_code))]
pub(super) fn cancel_share_f64(model: QueueModel, ahead: f64, prev_depth: f64) -> f64 {
    if matches!(model, QueueModel::RiskAverse)
        || ahead <= 0.0
        || !ahead.is_finite()
        || !prev_depth.is_finite()
        || prev_depth <= 0.0
    {
        return 0.0;
    }
    if ahead >= prev_depth {
        return 1.0;
    }
    model.cancel_share_ratio((ahead / prev_depth).clamp(0.0, 1.0))
}

/// Cancellation share in `[0, 1]` for `Decimal` queue depth.
pub(super) fn cancel_share_decimal(
    model: QueueModel,
    ahead: Decimal,
    prev_depth: Decimal,
) -> Decimal {
    if matches!(model, QueueModel::RiskAverse)
        || ahead <= Decimal::ZERO
        || prev_depth <= Decimal::ZERO
    {
        return Decimal::ZERO;
    }
    if ahead >= prev_depth {
        return Decimal::ONE;
    }
    let Some(ratio) = (ahead / prev_depth).to_f64() else {
        return Decimal::ONE;
    };
    let share = model.cancel_share_ratio(ratio.clamp(0.0, 1.0));
    Decimal::try_from(share)
        .unwrap_or(Decimal::ONE)
        .clamp(Decimal::ZERO, Decimal::ONE)
}

/// Advance `f64` queue ahead on a net book cancellation `(before, after)`.
/// Returns `(new_ahead, depleted)`.
#[cfg_attr(not(feature = "research-replay"), allow(dead_code))]
pub(super) fn advance_cancel_f64(
    model: QueueModel,
    ahead: f64,
    before: f64,
    after: f64,
) -> (f64, f64) {
    if !ahead.is_finite() || !before.is_finite() || !after.is_finite() || ahead <= 0.0 {
        return (ahead, 0.0);
    }
    let drop = (before - after).max(0.0);
    if drop <= 0.0 {
        return (ahead, 0.0);
    }
    let share = cancel_share_f64(model, ahead, before);
    let depleted = (share * drop)
        .max(ahead - after)
        .min(drop)
        .min(ahead)
        .max(0.0);
    ((ahead - depleted).max(0.0), depleted)
}

/// Advance `Decimal` queue ahead on a net book cancellation `(before, after)`.
/// Returns `(new_ahead, depleted)`.
pub(super) fn advance_cancel_decimal(
    model: QueueModel,
    ahead: Decimal,
    before: Decimal,
    after: Decimal,
) -> (Decimal, Decimal) {
    if ahead <= Decimal::ZERO || before <= after {
        return (ahead.max(Decimal::ZERO), Decimal::ZERO);
    }
    let drop = before - after;
    let share = cancel_share_decimal(model, ahead, before);
    let depleted = (share * drop)
        .max(ahead - after)
        .min(drop)
        .min(ahead)
        .max(Decimal::ZERO);
    ((ahead - depleted).max(Decimal::ZERO), depleted)
}

/// Advance `f64` queue ahead on a public trade print.
/// Returns `(new_ahead, remaining_fillable_volume)`.
#[cfg_attr(not(feature = "research-replay"), allow(dead_code))]
pub(super) fn advance_trade_f64(ahead: f64, trade_volume: f64, at_level: bool) -> (f64, f64) {
    if !at_level {
        return (0.0, trade_volume.max(0.0));
    }
    if trade_volume <= 0.0 || !trade_volume.is_finite() {
        return (ahead, 0.0);
    }
    let consumed = ahead.min(trade_volume).max(0.0);
    (
        (ahead - consumed).max(0.0),
        (trade_volume - consumed).max(0.0),
    )
}

/// Advance `Decimal` queue ahead on a public trade print.
/// Returns `(new_ahead, remaining_fillable_volume)`.
pub(super) fn advance_trade_decimal(
    ahead: Decimal,
    trade_volume: Decimal,
    at_level: bool,
) -> (Decimal, Decimal) {
    if !at_level {
        return (Decimal::ZERO, trade_volume.max(Decimal::ZERO));
    }
    if trade_volume <= Decimal::ZERO {
        return (ahead.max(Decimal::ZERO), Decimal::ZERO);
    }
    let consumed = trade_volume.min(ahead.max(Decimal::ZERO));
    (
        (ahead - consumed).max(Decimal::ZERO),
        (trade_volume - consumed).max(Decimal::ZERO),
    )
}

/// Separated feed arrival, order-entry (`req -> exch`), and response (`exch -> resp`)
/// delays in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LatencyDelayNs {
    pub feed_ns: u64,
    pub entry_ns: u64,
    pub resp_ns: u64,
}

/// Separated feed arrival, order-entry, and response delays rounded to milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LatencyDelayMs {
    pub feed_ms: u64,
    pub entry_ms: u64,
    pub resp_ms: u64,
}

impl LatencyDelayNs {
    /// Convert nanosecond delays to rounded millisecond delays.
    pub fn to_ms(self) -> LatencyDelayMs {
        LatencyDelayMs {
            feed_ms: ns_to_rounded_ms(self.feed_ns),
            entry_ms: ns_to_rounded_ms(self.entry_ns),
            resp_ms: ns_to_rounded_ms(self.resp_ns),
        }
    }

    #[cfg_attr(not(feature = "research-replay"), allow(dead_code))]
    pub fn entry_duration(self) -> Duration {
        Duration::from_nanos(self.entry_ns)
    }

    #[cfg_attr(not(feature = "research-replay"), allow(dead_code))]
    pub fn resp_duration(self) -> Duration {
        Duration::from_nanos(self.resp_ns)
    }
}

#[inline]
fn ns_to_rounded_ms(ns: u64) -> u64 {
    ns.saturating_add(NS_PER_MS / 2) / NS_PER_MS
}

/// Constant separated feed, order-entry, and ack/response latency model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConstantLatency {
    #[serde(default)]
    pub feed_ns: u64,
    pub entry_ns: u64,
    pub resp_ns: u64,
}

impl ConstantLatency {
    pub const fn from_ms(feed_ms: u64, entry_ms: u64, resp_ms: u64) -> Self {
        Self {
            feed_ns: feed_ms.saturating_mul(NS_PER_MS),
            entry_ns: entry_ms.saturating_mul(NS_PER_MS),
            resp_ns: resp_ms.saturating_mul(NS_PER_MS),
        }
    }

    pub fn validate(&self, max_delay_ms: u64) -> Result<()> {
        let cap_ns = max_delay_ms.saturating_mul(NS_PER_MS).min(MAX_LATENCY_NS);
        ensure!(
            self.feed_ns <= cap_ns && self.entry_ns <= cap_ns && self.resp_ns <= cap_ns,
            "constant latency exceeds maximum bound"
        );
        Ok(())
    }
}

/// Empirical order-latency telemetry point indexed by request timestamp `ts_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OrderLatencySample {
    pub ts_ms: u64,
    pub entry_ns: u64,
    pub resp_ns: u64,
    #[serde(default)]
    pub feed_ns: u64,
}

impl OrderLatencySample {
    #[cfg(test)]
    pub const fn from_ns(ts_ms: u64, entry_ns: u64, resp_ns: u64) -> Self {
        Self {
            ts_ms,
            entry_ns,
            resp_ns,
            feed_ns: 0,
        }
    }

    pub const fn with_feed_ns(ts_ms: u64, feed_ns: u64, entry_ns: u64, resp_ns: u64) -> Self {
        Self {
            ts_ms,
            entry_ns,
            resp_ns,
            feed_ns,
        }
    }

    /// Construct from causal millisecond telemetry `(req_ms, exch_ms, resp_ms)`.
    pub fn from_triplet_ms(req_ms: u64, exch_ms: u64, resp_ms: u64) -> Result<Self> {
        Self::from_triplet_ms_with_feed(req_ms, exch_ms, resp_ms, 0)
    }

    /// Construct from causal millisecond telemetry `(req_ms, exch_ms, resp_ms)` and feed delay.
    pub fn from_triplet_ms_with_feed(
        req_ms: u64,
        exch_ms: u64,
        resp_ms: u64,
        feed_ms: u64,
    ) -> Result<Self> {
        ensure!(
            req_ms <= exch_ms && exch_ms <= resp_ms,
            "non-causal empirical latency triplet (req_ms <= exch_ms <= resp_ms required)"
        );
        Ok(Self {
            ts_ms: req_ms,
            entry_ns: (exch_ms - req_ms).saturating_mul(NS_PER_MS),
            resp_ns: (resp_ms - exch_ms).saturating_mul(NS_PER_MS),
            feed_ns: feed_ms.saturating_mul(NS_PER_MS),
        })
    }
}

/// `hftbacktest`-aligned empirical order-latency interpolation model (`IntpOrderLatency`).
/// Interpolates `feed_ns`, `entry_ns` (`req -> exch`), and `resp_ns` (`exch -> resp`)
/// linearly over sorted telemetry samples and clamps outside `[first.ts_ms, last.ts_ms]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IntpOrderLatency {
    #[serde(default)]
    pub base_feed_ns: u64,
    pub samples: Vec<OrderLatencySample>,
}

impl IntpOrderLatency {
    pub fn new(samples: Vec<OrderLatencySample>) -> Result<Self> {
        let model = Self {
            base_feed_ns: 0,
            samples,
        };
        model.validate(MAX_LATENCY_NS / NS_PER_MS)?;
        Ok(model)
    }

    /// Build from `(ts_ms, entry_ns, resp_ns)` telemetry tuples.
    #[cfg(test)]
    pub fn from_ns_tuples(tuples: &[(u64, u64, u64)]) -> Result<Self> {
        let samples = tuples
            .iter()
            .map(|&(ts_ms, entry_ns, resp_ns)| {
                OrderLatencySample::from_ns(ts_ms, entry_ns, resp_ns)
            })
            .collect();
        Self::new(samples)
    }

    /// Build from `(req_ms, exch_ms, resp_ms)` telemetry triplets.
    #[cfg(test)]
    pub fn from_triplets_ms(triplets: &[(u64, u64, u64)]) -> Result<Self> {
        let samples = triplets
            .iter()
            .map(|&(req_ms, exch_ms, resp_ms)| {
                OrderLatencySample::from_triplet_ms(req_ms, exch_ms, resp_ms)
            })
            .collect::<Result<Vec<_>>>()?;
        Self::new(samples)
    }

    pub fn with_base_feed_ms(mut self, feed_ms: u64) -> Self {
        self.base_feed_ns = feed_ms.saturating_mul(NS_PER_MS);
        self
    }

    pub fn validate(&self, max_delay_ms: u64) -> Result<()> {
        ensure!(
            !self.samples.is_empty(),
            "IntpOrderLatency requires at least one telemetry sample"
        );
        let cap_ns = max_delay_ms.saturating_mul(NS_PER_MS).min(MAX_LATENCY_NS);
        ensure!(
            self.base_feed_ns <= cap_ns,
            "IntpOrderLatency base_feed_ns exceeds maximum bound"
        );
        for (idx, sample) in self.samples.iter().enumerate() {
            ensure!(
                self.base_feed_ns.saturating_add(sample.feed_ns) <= cap_ns
                    && sample.entry_ns <= cap_ns
                    && sample.resp_ns <= cap_ns,
                "IntpOrderLatency sample latency exceeds maximum bound"
            );
            if idx > 0 {
                ensure!(
                    self.samples[idx - 1].ts_ms <= sample.ts_ms,
                    "IntpOrderLatency samples must be ordered by non-decreasing ts_ms"
                );
            }
        }
        Ok(())
    }
}

/// Latency model interface returning separated feed, entry, and response delays.
pub trait OrderLatencyModel {
    fn delay_ns(&self, ts_ms: u64) -> LatencyDelayNs;

    fn delay_ms(&self, ts_ms: u64) -> LatencyDelayMs {
        self.delay_ns(ts_ms).to_ms()
    }
}

impl OrderLatencyModel for ConstantLatency {
    fn delay_ns(&self, _ts_ms: u64) -> LatencyDelayNs {
        LatencyDelayNs {
            feed_ns: self.feed_ns,
            entry_ns: self.entry_ns,
            resp_ns: self.resp_ns,
        }
    }
}

impl OrderLatencyModel for IntpOrderLatency {
    fn delay_ns(&self, ts_ms: u64) -> LatencyDelayNs {
        debug_assert!(!self.samples.is_empty());
        let Some(first) = self.samples.first() else {
            return LatencyDelayNs {
                feed_ns: self.base_feed_ns,
                entry_ns: 0,
                resp_ns: 0,
            };
        };
        let last = self.samples.last().expect("non-empty samples");
        if ts_ms <= first.ts_ms {
            return LatencyDelayNs {
                feed_ns: self.base_feed_ns.saturating_add(first.feed_ns),
                entry_ns: first.entry_ns,
                resp_ns: first.resp_ns,
            };
        }
        if ts_ms >= last.ts_ms {
            return LatencyDelayNs {
                feed_ns: self.base_feed_ns.saturating_add(last.feed_ns),
                entry_ns: last.entry_ns,
                resp_ns: last.resp_ns,
            };
        }
        let idx = self.samples.partition_point(|s| s.ts_ms <= ts_ms);
        let s0 = self.samples[idx - 1];
        let s1 = self.samples[idx];
        let span = s1.ts_ms - s0.ts_ms;
        if span == 0 {
            return LatencyDelayNs {
                feed_ns: self.base_feed_ns.saturating_add(s0.feed_ns),
                entry_ns: s0.entry_ns,
                resp_ns: s0.resp_ns,
            };
        }
        let alpha = ((ts_ms - s0.ts_ms) as f64 / span as f64).clamp(0.0, 1.0);
        LatencyDelayNs {
            feed_ns: self
                .base_feed_ns
                .saturating_add(interp_u64(s0.feed_ns, s1.feed_ns, alpha)),
            entry_ns: interp_u64(s0.entry_ns, s1.entry_ns, alpha),
            resp_ns: interp_u64(s0.resp_ns, s1.resp_ns, alpha),
        }
    }
}

#[inline]
fn interp_u64(a: u64, b: u64, alpha: f64) -> u64 {
    (a as f64 + alpha * (b as f64 - a as f64)).round().max(0.0) as u64
}

/// Unified runtime latency model selector (`ConstantLatency` or `IntpOrderLatency`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OrderLatencyModelKind {
    Constant(ConstantLatency),
    Intp(IntpOrderLatency),
}

impl OrderLatencyModelKind {
    pub fn validate(&self, max_delay_ms: u64) -> Result<()> {
        match self {
            Self::Constant(c) => c.validate(max_delay_ms),
            Self::Intp(intp) => intp.validate(max_delay_ms),
        }
    }
}

impl OrderLatencyModel for OrderLatencyModelKind {
    fn delay_ns(&self, ts_ms: u64) -> LatencyDelayNs {
        match self {
            Self::Constant(c) => c.delay_ns(ts_ms),
            Self::Intp(intp) => intp.delay_ns(ts_ms),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_touch_and_visibility_gap_bound_inferred_cancellations() {
        let mut history = ReplayQueueDepth::new(0);
        let mut drops = Vec::new();
        let timing = (10, 30, 200);
        history.book(50, 100, 50, timing, |a, b| drops.push(a - b));
        history.book(100, 60, 100, timing, |a, b| drops.push(a - b));
        history.trade(105, 30, 130, 10, 200);
        history.book(100, 60, 140, timing, |a, b| drops.push(a - b));
        assert!(drops.is_empty());
        history.book(141, 60, 141, timing, |a, b| drops.push(a - b));
        assert_eq!(drops, [10]);
        history.trade(145, 40, 145, 10, 200);
        history.reset(146);
        // Depth at 150 could still predate the already seen trade.
        history.book(150, 100, 150, timing, |a, b| drops.push(a - b));
        history.book(158, 60, 158, timing, |a, b| drops.push(a - b));
        history.book(200, 60, 200, timing, |a, b| drops.push(a - b));
        assert_eq!(drops, [10]);
        history.book(230, 40, 230, timing, |a, b| drops.push(a - b));
        history.book(271, 40, 271, timing, |a, b| drops.push(a - b));
        assert_eq!(drops, [10, 20]);
    }

    #[test]
    fn queue_models_satisfy_cancellation_monotonicity_and_decimal_f64_parity() {
        let risk_averse = QueueModel::from(RiskAverseQueueModel);
        let power3 = QueueModel::from(PowerProbQueueModel { exponent: 3.0 });
        let power2 = QueueModel::from(PowerProbQueueModel { exponent: 2.0 });
        let power1 = QueueModel::from(PowerProbQueueModel { exponent: 1.0 });
        let log_prob = QueueModel::from(LogProbQueueModel);

        // Front-half queue position (x in (0, 0.5)):
        // RiskAverse (0) <= PowerProb(3) <= PowerProb(2) <= PowerProb(1).
        for &(ahead, before, after) in &[
            (10.0, 100.0, 60.0),
            (25.0, 100.0, 50.0),
            (40.0, 100.0, 70.0),
        ] {
            let (ra_next, ra_dep) = advance_cancel_f64(risk_averse, ahead, before, after);
            let (p3_next, p3_dep) = advance_cancel_f64(power3, ahead, before, after);
            let (p2_next, p2_dep) = advance_cancel_f64(power2, ahead, before, after);
            let (p1_next, p1_dep) = advance_cancel_f64(power1, ahead, before, after);
            assert_eq!(ra_dep, 0.0);
            assert_eq!(ra_next, ahead);
            assert!(
                ra_dep <= p3_dep && p3_dep <= p2_dep && p2_dep <= p1_dep,
                "expected monotonicity at ahead={ahead}, before={before}, after={after}: \
                 ra={ra_dep}, p3={p3_dep}, p2={p2_dep}, p1={p1_dep}"
            );
            assert!(p1_next <= p2_next && p2_next <= p3_next && p3_next <= ra_next);

            // Exact parity between Decimal and f64 queue math.
            for model in [risk_averse, power3, power2, power1, log_prob] {
                let (_, dep_f64) = advance_cancel_f64(model, ahead, before, after);
                let (_, dep_dec) = advance_cancel_decimal(
                    model,
                    Decimal::try_from(ahead).unwrap(),
                    Decimal::try_from(before).unwrap(),
                    Decimal::try_from(after).unwrap(),
                );
                assert!(
                    (dep_f64 - dep_dec.to_f64().unwrap()).abs() < 1e-12,
                    "f64/Decimal mismatch for {:?}: f64={dep_f64}, dec={dep_dec}",
                    model
                );
            }
        }

        // When visible depth drops below `ahead`, RiskAverse clamps ahead to visible depth
        // and still never depletes more than any probabilistic model.
        let (ra_next, ra_dep) = advance_cancel_f64(risk_averse, 80.0, 100.0, 50.0);
        let (_, p1_dep) = advance_cancel_f64(power1, 80.0, 100.0, 50.0);
        let (_, p3_dep) = advance_cancel_f64(power3, 80.0, 100.0, 50.0);
        assert_eq!(ra_next, 50.0);
        assert_eq!(ra_dep, 30.0);
        assert!(ra_dep <= p1_dep && p1_dep <= p3_dep);

        // Trade progression parity and RiskAverse trade-only progression.
        let (ahead_f, rem_f) = advance_trade_f64(10.0, 15.0, true);
        let (ahead_d, rem_d) = advance_trade_decimal(Decimal::from(10), Decimal::from(15), true);
        assert_eq!((ahead_f, rem_f), (0.0, 5.0));
        assert_eq!((ahead_d, rem_d), (Decimal::ZERO, Decimal::from(5)));
        assert_eq!(advance_trade_f64(10.0, 4.0, false), (0.0, 4.0));
    }

    #[test]
    fn log_prob_queue_model_bounds_and_symmetry() {
        let model = LogProbQueueModel;
        assert_eq!(model.cancel_share_ratio(-0.5), 0.0);
        assert_eq!(model.cancel_share_ratio(0.0), 0.0);
        assert!((model.cancel_share_ratio(0.5) - 0.5).abs() < 1e-12);
        assert_eq!(model.cancel_share_ratio(1.0), 1.0);
        assert_eq!(model.cancel_share_ratio(1.5), 1.0);
        assert_eq!(model.cancel_share_ratio(f64::NAN), 0.0);

        let mut prev = 0.0;
        for step in 1..=99 {
            let x = step as f64 / 100.0;
            let share = model.cancel_share_ratio(x);
            let sym = model.cancel_share_ratio(1.0 - x);
            assert!(share >= 0.0 && share <= 1.0);
            assert!(share > prev, "LogProb share must be strictly increasing");
            assert!((share + sym - 1.0).abs() < 1e-12);
            prev = share;
        }
    }

    #[test]
    fn intp_order_latency_interpolates_and_clamps_across_samples() {
        // Empirical triplets: (req_ms, exch_ms, resp_ms)
        let model = IntpOrderLatency::from_triplets_ms(&[
            (1_000, 1_010, 1_030), // entry=10ms, resp=20ms
            (2_000, 2_030, 2_070), // entry=30ms, resp=40ms
        ])
        .unwrap()
        .with_base_feed_ms(5);
        model.validate(2_000).unwrap();

        // Clamp before first sample.
        assert_eq!(
            model.delay_ms(500),
            LatencyDelayMs {
                feed_ms: 5,
                entry_ms: 10,
                resp_ms: 20,
            }
        );
        // Exact midpoint interpolation.
        assert_eq!(
            model.delay_ms(1_500),
            LatencyDelayMs {
                feed_ms: 5,
                entry_ms: 20,
                resp_ms: 30,
            }
        );
        // Quarter-point interpolation with nanosecond resolution.
        let quarter = model.delay_ns(1_250);
        assert_eq!(quarter.feed_ns, 5 * NS_PER_MS);
        assert_eq!(quarter.entry_ns, 15 * NS_PER_MS);
        assert_eq!(quarter.resp_ns, 25 * NS_PER_MS);
        // Clamp after last sample.
        assert_eq!(
            model.delay_ms(9_999),
            LatencyDelayMs {
                feed_ms: 5,
                entry_ms: 30,
                resp_ms: 40,
            }
        );

        // Per-sample feed_ns + ConstantLatency equivalence.
        let ns_model = IntpOrderLatency::new(vec![
            OrderLatencySample::with_feed_ns(100, 2_000_000, 10_000_000, 15_000_000),
            OrderLatencySample::with_feed_ns(200, 6_000_000, 20_000_000, 25_000_000),
        ])
        .unwrap();
        assert_eq!(
            ns_model.delay_ns(150),
            LatencyDelayNs {
                feed_ns: 4_000_000,
                entry_ns: 15_000_000,
                resp_ns: 20_000_000,
            }
        );

        let constant = ConstantLatency::from_ms(5, 10, 20);
        assert_eq!(
            constant.delay_ms(1_500),
            LatencyDelayMs {
                feed_ms: 5,
                entry_ms: 10,
                resp_ms: 20,
            }
        );

        // Reject empty, unsorted, or non-causal triplets.
        assert!(IntpOrderLatency::from_ns_tuples(&[]).is_err());
        assert!(IntpOrderLatency::from_ns_tuples(&[(200, 10, 10), (100, 10, 10)]).is_err());
        assert!(OrderLatencySample::from_triplet_ms(200, 190, 250).is_err());
        assert!(OrderLatencySample::from_triplet_ms(200, 210, 205).is_err());
    }
}
