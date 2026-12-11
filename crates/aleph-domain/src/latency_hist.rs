//! Lock-free zero-allocation 6-stage microsecond HDR latency histogram.

use crate::ids::{LatencyStage, LatencyTrace};
use std::sync::atomic::{AtomicU64, Ordering};

/// Linear resolution for `0..32` microseconds (`1 us` per bucket), followed by 18 log2 octaves
/// with 16 sub-buckets each (`<= 6.25%` relative width up to ~8.39s), plus 1 overflow bucket.
const LINEAR_BUCKETS: usize = 32;
const SUB_BUCKET_BITS: u32 = 4;
const SUB_BUCKETS_PER_OCTAVE: usize = 1 << SUB_BUCKET_BITS;
const NUM_OCTAVES: usize = 18;
const BUCKET_COUNT: usize = LINEAR_BUCKETS + NUM_OCTAVES * SUB_BUCKETS_PER_OCTAVE + 1;

/// Six tracked end-to-end execution pipeline latency intervals.
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineLatencyStage {
    FeedToDecision = 0,
    DecisionToRisk = 1,
    RiskToSigned = 2,
    SignedToWire = 3,
    WireToAck = 4,
    DecisionToAck = 5,
}

impl PipelineLatencyStage {
    pub const ALL: [Self; 6] = [
        Self::FeedToDecision,
        Self::DecisionToRisk,
        Self::RiskToSigned,
        Self::SignedToWire,
        Self::WireToAck,
        Self::DecisionToAck,
    ];

    /// Stable snake_case identifier used by structured latency summary logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FeedToDecision => "feed_to_decision",
            Self::DecisionToRisk => "decision_to_risk",
            Self::RiskToSigned => "risk_to_signed",
            Self::SignedToWire => "signed_to_wire",
            Self::WireToAck => "wire_to_ack",
            Self::DecisionToAck => "decision_to_ack",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HistogramSummary {
    pub count: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub p99_9_us: u64,
    pub max_us: u64,
    pub mean_us: u64,
}

#[inline]
const fn bucket_index(us: u64) -> usize {
    if us < LINEAR_BUCKETS as u64 {
        return us as usize;
    }
    let msb = 63 - us.leading_zeros();
    let octave = (msb - 5) as usize;
    if octave >= NUM_OCTAVES {
        return BUCKET_COUNT - 1;
    }
    let shift = msb - SUB_BUCKET_BITS;
    let sub = ((us >> shift) & ((SUB_BUCKETS_PER_OCTAVE as u64) - 1)) as usize;
    LINEAR_BUCKETS + octave * SUB_BUCKETS_PER_OCTAVE + sub
}

#[inline]
const fn bucket_upper_us(idx: usize) -> u64 {
    if idx < LINEAR_BUCKETS {
        return idx as u64;
    }
    if idx >= BUCKET_COUNT - 1 {
        return 1_u64 << (5 + NUM_OCTAVES);
    }
    let rel = idx - LINEAR_BUCKETS;
    let octave = rel / SUB_BUCKETS_PER_OCTAVE;
    let sub = rel % SUB_BUCKETS_PER_OCTAVE;
    let msb = octave as u32 + 5;
    let base = 1_u64 << msb;
    let step = 1_u64 << (msb - SUB_BUCKET_BITS);
    base + ((sub as u64 + 1) * step) - 1
}

/// Lock-free single-stage microsecond histogram with fixed inline atomic storage.
#[derive(Debug)]
pub struct StageHistogram {
    buckets: [AtomicU64; BUCKET_COUNT],
    count: AtomicU64,
    sum_us: AtomicU64,
    max_us: AtomicU64,
}

impl Default for StageHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl StageHistogram {
    pub const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; BUCKET_COUNT],
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn record_us(&self, us: u64) {
        let idx = bucket_index(us);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_ns(&self, ns: u64) {
        self.record_us(ns / 1_000);
    }

    pub fn snapshot(&self) -> HistogramSummary {
        let count = self.count.load(Ordering::Relaxed);
        if count == 0 {
            return HistogramSummary::default();
        }
        let max_us = self.max_us.load(Ordering::Relaxed);
        let sum_us = self.sum_us.load(Ordering::Relaxed);

        let target =
            |num: u64, den: u64| -> u64 { (count.saturating_mul(num)).div_ceil(den).max(1) };
        let t50 = target(50, 100);
        let t95 = target(95, 100);
        let t99 = target(99, 100);
        let t999 = target(999, 1000);

        let mut cumulative = 0_u64;
        let mut p50 = None;
        let mut p95 = None;
        let mut p99 = None;
        let mut p999 = None;

        for (idx, bucket) in self.buckets.iter().enumerate() {
            let c = bucket.load(Ordering::Relaxed);
            if c == 0 {
                continue;
            }
            cumulative = cumulative.saturating_add(c);
            let val = bucket_upper_us(idx).min(max_us);
            if p50.is_none() && cumulative >= t50 {
                p50 = Some(val);
            }
            if p95.is_none() && cumulative >= t95 {
                p95 = Some(val);
            }
            if p99.is_none() && cumulative >= t99 {
                p99 = Some(val);
            }
            if p999.is_none() && cumulative >= t999 {
                p999 = Some(val);
            }
        }

        HistogramSummary {
            count,
            p50_us: p50.unwrap_or(max_us),
            p95_us: p95.unwrap_or(max_us),
            p99_us: p99.unwrap_or(max_us),
            p99_9_us: p999.unwrap_or(max_us),
            max_us,
            mean_us: sum_us / count,
        }
    }
}

/// Lock-free zero-allocation 6-stage HDR latency histogram.
#[derive(Debug, Default)]
pub struct LatencyHistogram6 {
    stages: [StageHistogram; 6],
}

pub type HdrHistogram = LatencyHistogram6;

impl LatencyHistogram6 {
    pub const fn new() -> Self {
        Self {
            stages: [
                StageHistogram::new(),
                StageHistogram::new(),
                StageHistogram::new(),
                StageHistogram::new(),
                StageHistogram::new(),
                StageHistogram::new(),
            ],
        }
    }

    #[inline]
    pub fn record_us(&self, stage: PipelineLatencyStage, us: u64) {
        self.stages[stage as usize].record_us(us);
    }

    #[inline]
    pub fn record_ns(&self, stage: PipelineLatencyStage, ns: u64) {
        self.stages[stage as usize].record_ns(ns);
    }

    /// Record all populated stage deltas from a [`LatencyTrace`] without allocating.
    #[inline]
    pub fn record_trace(&self, trace: &LatencyTrace) {
        const PAIRS: [(PipelineLatencyStage, LatencyStage, LatencyStage); 6] = [
            (
                PipelineLatencyStage::FeedToDecision,
                LatencyStage::FeedReceipt,
                LatencyStage::StrategyDecision,
            ),
            (
                PipelineLatencyStage::DecisionToRisk,
                LatencyStage::StrategyDecision,
                LatencyStage::RiskAdmitted,
            ),
            (
                PipelineLatencyStage::RiskToSigned,
                LatencyStage::RiskAdmitted,
                LatencyStage::Signed,
            ),
            (
                PipelineLatencyStage::SignedToWire,
                LatencyStage::Signed,
                LatencyStage::WireSent,
            ),
            (
                PipelineLatencyStage::WireToAck,
                LatencyStage::WireSent,
                LatencyStage::VenueAck,
            ),
            (
                PipelineLatencyStage::DecisionToAck,
                LatencyStage::StrategyDecision,
                LatencyStage::VenueAck,
            ),
        ];

        for (stage, from, to) in PAIRS {
            if let Some(delta_ns) = trace.stage_delta_ns(from, to) {
                self.record_ns(stage, delta_ns);
            }
        }
    }

    pub fn snapshot(&self, stage: PipelineLatencyStage) -> HistogramSummary {
        self.stages[stage as usize].snapshot()
    }

    pub fn snapshot_all(&self) -> [HistogramSummary; 6] {
        std::array::from_fn(|i| self.stages[i].snapshot())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{MonotonicNs, ReceiptNs};

    #[test]
    fn histogram_records_and_computes_percentiles() {
        let hist = LatencyHistogram6::new();
        for us in 1..=1000_u64 {
            hist.record_us(PipelineLatencyStage::DecisionToAck, us);
        }
        let s = hist.snapshot(PipelineLatencyStage::DecisionToAck);
        assert_eq!(s.count, 1000);
        assert_eq!(s.max_us, 1000);
        assert!((470..=530).contains(&s.p50_us), "p50={}", s.p50_us);
        assert!((900..=1000).contains(&s.p95_us), "p95={}", s.p95_us);
        assert!((960..=1000).contains(&s.p99_us), "p99={}", s.p99_us);
        assert!((960..=1000).contains(&s.p99_9_us), "p99.9={}", s.p99_9_us);
    }

    #[test]
    fn histogram_records_all_six_stages_from_latency_trace() {
        let hist = HdrHistogram::new();
        let mut trace = LatencyTrace::new();
        trace.set_feed_receipt(ReceiptNs(10_000));
        trace.set_strategy_decision(MonotonicNs(25_000));
        trace.set_risk_admitted(MonotonicNs(30_000));
        trace.set_signed(MonotonicNs(65_000));
        trace.set_wire_sent(MonotonicNs(75_000));
        trace.set_venue_ack(MonotonicNs(1_075_000));
        hist.record_trace(&trace);

        assert_eq!(
            hist.snapshot(PipelineLatencyStage::FeedToDecision).max_us,
            15
        );
        assert_eq!(
            hist.snapshot(PipelineLatencyStage::DecisionToRisk).max_us,
            5
        );
        assert_eq!(hist.snapshot(PipelineLatencyStage::RiskToSigned).max_us, 35);
        assert_eq!(hist.snapshot(PipelineLatencyStage::SignedToWire).max_us, 10);
        assert_eq!(hist.snapshot(PipelineLatencyStage::WireToAck).max_us, 1_000);
        assert_eq!(
            hist.snapshot(PipelineLatencyStage::DecisionToAck).max_us,
            1_050
        );
        assert_eq!(
            PipelineLatencyStage::ALL.map(PipelineLatencyStage::as_str),
            [
                "feed_to_decision",
                "decision_to_risk",
                "risk_to_signed",
                "signed_to_wire",
                "wire_to_ack",
                "decision_to_ack",
            ]
        );
    }
}
